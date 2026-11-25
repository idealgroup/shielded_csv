//! What wallets and couriers compute for each other: the signatures that
//! authorise mailbox access and backup uploads, and the HPKE envelope every
//! courier message travels in (spec: Mailbox keys, Courier messages).
//!
//! None of this is in a circuit, so the hashes are BIP340 tagged SHA-256
//! hashes ([`tagged_hash`]) rather than the protocol hash of
//! [`crate::hash`]. A length-prefixed field is its BigSize length followed by
//! its bytes ([`push_prefixed`]).

use bitcoin::hashes::{Hash, HashEngine, sha256};
use bitcoin_hpke::{
    Deserializable, OpModeR, OpModeS, Serializable, aead::ChaCha20Poly1305, kdf::HkdfSha256,
    kem::SecpK256HkdfSha256,
};
use secp256k1::{Message, Parity, SECP256K1};

use crate::claim::sigil::Signature;
use crate::resource::id::{MailboxId, PrivateKey, PublicKey};

type Kem = SecpK256HkdfSha256;
type KemPublic = <Kem as bitcoin_hpke::Kem>::PublicKey;
type KemPrivate = <Kem as bitcoin_hpke::Kem>::PrivateKey;
type Encapped = <Kem as bitcoin_hpke::Kem>::EncappedKey;

/// Tag of [`mailbox_message`].
pub const TAG_MAILBOX: &str = "scsv/mbox";
/// Tag of [`backup_message`](crate::backup::backup_message).
pub const TAG_BACKUP: &str = "scsv/backup";
/// Tag of a payment request's signed hash.
pub const TAG_REQUEST: &str = "scsv/request";
/// Tag of the envelope's HPKE `info`.
pub const TAG_ENVELOPE: &str = "scsv/envelope";

/// The envelope version this implementation seals and opens.
pub const ENVELOPE_VERSION: u8 = 0;

/// How long a mailbox signature stays valid either side of the courier's
/// clock.
pub const MAILBOX_WINDOW_SECS: u64 = 5 * 60;

/// The BIP340 tagged hash `SHA256(SHA256(tag) ‖ SHA256(tag) ‖ data)`.
pub fn tagged_hash(tag: &str, data: &[u8]) -> [u8; 32] {
    let tag = sha256::Hash::hash(tag.as_bytes());
    let mut engine = sha256::Hash::engine();
    engine.input(tag.as_ref());
    engine.input(tag.as_ref());
    engine.input(data);
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// Append `n` as a Lightning BigSize.
pub fn push_bigsize(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=0xfc => out.push(n as u8),
        0xfd..=0xffff => {
            out.push(0xfd);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(0xfe);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ => {
            out.push(0xff);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
}

/// Append `bytes` length-prefixed: its BigSize length, then the bytes.
pub fn push_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    push_bigsize(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// A BIP340 signature by `key` over the 32-byte `message`.
pub fn sign(key: &PrivateKey, message: &[u8; 32]) -> Signature {
    let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &key.0);
    Signature(SECP256K1.sign_schnorr_no_aux_rand(&Message::from_digest(*message), &keypair))
}

/// Whether `signature` is `key`'s over `message`.
pub fn verify(key: &PublicKey, message: &[u8; 32], signature: &Signature) -> bool {
    SECP256K1
        .verify_schnorr(&signature.0, &Message::from_digest(*message), &key.0)
        .is_ok()
}

/// What a mailbox request is signed over:
///
/// ```text
/// H_mbox(len ‖ origin ‖ len ‖ method ‖ len ‖ target ‖ t_be64)
/// ```
///
/// `origin` is the courier's RFC 6454 ASCII origin, `method` the HTTP method
/// in uppercase, `target` the path and any `?query` exactly as sent, and `t`
/// seconds since the Unix epoch. Binding the origin is what keeps a courier
/// from replaying a wallet's request at another courier.
pub fn mailbox_message(origin: &str, method: &str, target: &str, t: u64) -> [u8; 32] {
    let mut preimage = Vec::new();
    push_prefixed(&mut preimage, origin.as_bytes());
    push_prefixed(&mut preimage, method.as_bytes());
    push_prefixed(&mut preimage, target.as_bytes());
    preimage.extend_from_slice(&t.to_be_bytes());
    tagged_hash(TAG_MAILBOX, &preimage)
}

/// Whether `t` is within [`MAILBOX_WINDOW_SECS`] of `now`.
pub fn fresh(t: u64, now: u64) -> bool {
    t.abs_diff(now) <= MAILBOX_WINDOW_SECS
}

/// The `Authorization` header value for a mailbox request:
/// `Mailbox <hex(subject ‖ t ‖ σ)>`, where `subject` is an address's mailbox opening
/// `Q ‖ b` or, for a backup, its 32-byte key.
pub fn authorization(subject: &[u8], t: u64, signature: &Signature) -> String {
    let mut bytes = subject.to_vec();
    bytes.extend_from_slice(&t.to_be_bytes());
    bytes.extend_from_slice(&signature.0.serialize());
    format!("Mailbox {}", hex::encode(bytes))
}

/// Parse an `Authorization` header value into `(subject, t, σ)`, where the
/// subject is `subject_len` bytes.
pub fn parse_authorization(header: &str, subject_len: usize) -> Option<(Vec<u8>, u64, Signature)> {
    let bytes = hex::decode(header.strip_prefix("Mailbox ")?).ok()?;
    if bytes.len() != subject_len + 8 + 64 {
        return None;
    }
    let (subject, rest) = bytes.split_at(subject_len);
    let t = u64::from_be_bytes(rest[..8].try_into().expect("8 bytes"));
    let signature = secp256k1::schnorr::Signature::from_slice(&rest[8..]).ok()?;
    Some((subject.to_vec(), t, Signature(signature)))
}

/// Where wallets reach the courier: the public base URL, split into what
/// signatures cover. Configured, never taken from a request's `Host`, which a
/// relaying courier could choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    /// The origin in RFC 6454 ASCII form: `scheme://host[:port]`, lowercase,
    /// the port only if not the scheme's default.
    pub origin: String,
    /// The path a proxy serves the courier under, without a trailing slash;
    /// empty if none. A wallet signs the targets it sends, prefix included,
    /// while the courier receives them with the prefix stripped.
    pub prefix: String,
}

impl PublicUrl {
    /// Split `url`, which must be lowercase ASCII `http(s)://host[:port]` and
    /// an optional path, with no userinfo, query or fragment.
    pub fn parse(url: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "[courier] url must be a lowercase `http(s)://host[:port][/path]` with no \
                 userinfo, query or fragment, and no default port: {url}"
            )
        };
        let (scheme, rest) = url
            .split_once("://")
            .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
            .ok_or_else(invalid)?;
        let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
        let default_port = if scheme == "http" { ":80" } else { ":443" };
        // The path is signed as written, so it must be one an HTTP client
        // sends unchanged: unreserved characters, no empty or dot segments.
        let plain_path = path
            .trim_end_matches('/')
            .split('/')
            .skip(1)
            .all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            });
        // So must the authority: a host of letters, digits, dots and hyphens
        // or a bracketed IPv6 literal, and a port of digits with no leading
        // zero.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, _)) if !host.ends_with(']') && host.contains(':') => (authority, None),
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let plain_host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            Some(ipv6) => {
                !ipv6.is_empty()
                    && ipv6
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
            }
            None => {
                !host.is_empty()
                    && host.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-'
                    })
            }
        };
        let plain_port = port.is_none_or(|port| {
            !port.is_empty()
                && !port.starts_with('0')
                && port.len() <= 5
                && port.bytes().all(|b| b.is_ascii_digit())
        });
        if authority.is_empty()
            || authority.ends_with(default_port)
            || url != url.to_ascii_lowercase()
            || !url.is_ascii()
            || url.contains(['?', '#', '@', ' '])
            || !plain_path
            || !plain_host
            || !plain_port
        {
            return Err(invalid());
        }
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            prefix: path.trim_end_matches('/').to_string(),
        })
    }
}

/// Whose message this is: what an envelope's `info` separates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A courier message posted to a mailbox.
    Message = 0,
    /// A courier's response listing a mailbox.
    List = 1,
    /// An authenticated commitment to a recoverable coin handoff.
    Attribution = 2,
}

/// The envelope's HPKE `info`:
/// `H_env(len ‖ hrp ‖ version ‖ purpose ‖ mailbox_R)`.
pub fn envelope_info(hrp: &str, purpose: Purpose, recipient: &MailboxId) -> [u8; 32] {
    let mut preimage = Vec::new();
    push_prefixed(&mut preimage, hrp.as_bytes());
    preimage.push(ENVELOPE_VERSION);
    preimage.push(purpose as u8);
    preimage.extend_from_slice(&recipient.0);
    tagged_hash(TAG_ENVELOPE, &preimage)
}

/// The HPKE public key an x-only key stands for: the point with even `y`.
fn kem_public(key: &PublicKey) -> KemPublic {
    let point = secp256k1::PublicKey::from_x_only_public_key(key.0, Parity::Even);
    KemPublic::from_bytes(&point.serialize_uncompressed()).expect("a valid point")
}

/// The HPKE private key matching [`kem_public`] of `key`'s x-only public key:
/// `key`, negated if its point has odd `y`.
fn kem_private(key: &PrivateKey) -> KemPrivate {
    let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &key.0);
    let (_, parity) = keypair.x_only_public_key();
    let secret = match parity {
        Parity::Even => key.0,
        Parity::Odd => key.0.negate(),
    };
    KemPrivate::from_bytes(&secret.secret_bytes()).expect("a valid secret key")
}

/// The length of an envelope's encapsulated key: an uncompressed SEC1 point.
pub const ENC_BYTES: usize = 65;

/// Seal `plaintext` to `recipient`'s key as `enc ‖ ct`: in anonymous mode
/// (HPKE base) when `sender` is `None`, else in authenticated mode (HPKE auth)
/// under the sender's key.
pub fn seal(
    recipient: &PublicKey,
    sender: Option<&PrivateKey>,
    info: &[u8; 32],
    plaintext: &[u8],
    rng: &mut impl rand::Rng,
) -> Vec<u8> {
    let mode = match sender {
        None => OpModeS::Base,
        Some(key) => {
            let private = kem_private(key);
            let public = kem_public(&key.derive_pubkey());
            OpModeS::Auth((private, public))
        }
    };
    let (enc, ct) = bitcoin_hpke::single_shot_seal::<ChaCha20Poly1305, HkdfSha256, Kem, _>(
        &mode,
        &kem_public(recipient),
        info,
        plaintext,
        &[],
        &mut HpkeRng(rng),
    )
    .expect("sealing to a valid key cannot fail");
    let mut out = enc.to_bytes().to_vec();
    out.extend_from_slice(&ct);
    out
}

/// Open an envelope sealed to `recipient`: in anonymous mode when `sender` is
/// `None`, else in authenticated mode from `sender`. `None` if it does not
/// open in that mode.
pub fn open(
    recipient: &PrivateKey,
    sender: Option<&PublicKey>,
    info: &[u8; 32],
    envelope: &[u8],
) -> Option<Vec<u8>> {
    if envelope.len() < ENC_BYTES {
        return None;
    }
    let (enc, ct) = envelope.split_at(ENC_BYTES);
    let enc = Encapped::from_bytes(enc).ok()?;
    let mode = match sender {
        None => OpModeR::Base,
        Some(key) => OpModeR::Auth(kem_public(key)),
    };
    bitcoin_hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, Kem>(
        &mode,
        &kem_private(recipient),
        &enc,
        info,
        ct,
        &[],
    )
    .ok()
}

/// The `rand_core` 0.6 interface HPKE draws its ephemeral keys through, over
/// the workspace's `rand`.
struct HpkeRng<'a, R: rand::Rng>(&'a mut R);

impl<R: rand::Rng> bitcoin_hpke::rand_core::RngCore for HpkeRng<'_, R> {
    fn next_u32(&mut self) -> u32 {
        self.0.next_u32()
    }
    fn next_u64(&mut self) -> u64 {
        self.0.next_u64()
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.fill_bytes(dest)
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), bitcoin_hpke::rand_core::Error> {
        self.0.fill_bytes(dest);
        Ok(())
    }
}

impl<R: rand::Rng> bitcoin_hpke::rand_core::CryptoRng for HpkeRng<'_, R> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;
    use rand::SeedableRng;

    fn key(index: u32) -> PrivateKey {
        IDSeed([3u8; 32]).mailbox_key(index)
    }

    #[test]
    fn the_public_url_splits_into_origin_and_prefix() {
        let parse = |url| PublicUrl::parse(url).unwrap();
        let url = parse("https://c.example/courier/");
        assert_eq!(
            (url.origin.as_str(), url.prefix.as_str()),
            ("https://c.example", "/courier")
        );
        let url = parse("http://127.0.0.1:8110");
        assert_eq!(
            (url.origin.as_str(), url.prefix.as_str()),
            ("http://127.0.0.1:8110", "")
        );
        assert_eq!(parse("https://c.example/a/b").prefix, "/a/b");
        assert_eq!(parse("http://[::1]:8110").origin, "http://[::1]:8110");
        assert_eq!(
            parse("https://c.example:8443").origin,
            "https://c.example:8443"
        );
        for bad in [
            "ftp://c.example",
            "c.example",
            "https://",
            "https://C.example",
            "https://c.example/Courier",
            "https://c.example:443",
            "http://c.example:80/x",
            "https://u@c.example",
            "https://c.example/x?q=1",
            "https://c.example/x#f",
            "https://c.example//x",
            "https://c.example/a/../b",
            "https://c.example/a%20b",
            "https://c.example/{x}",
            "https://c.example:0443",
            "https://c.example:",
            "https://c.example\\x",
            "https://c%2eexample",
            "https://c.exa\tmple",
            "https://[]",
        ] {
            assert!(PublicUrl::parse(bad).is_err(), "{bad}");
        }
    }

    /// A key whose point has odd `y` still opens what was sealed to its
    /// x-only form, in both modes, from both parities of sender.
    #[test]
    fn envelopes_open_in_their_own_mode_only() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let info = envelope_info("rscsv", Purpose::Message, &MailboxId([1u8; 32]));
        let parities: Vec<_> = (0..8)
            .map(|i| {
                let k = key(i);
                let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &k.0);
                (k, keypair.x_only_public_key().1)
            })
            .collect();
        assert!(parities.iter().any(|(_, p)| *p == Parity::Odd));
        assert!(parities.iter().any(|(_, p)| *p == Parity::Even));
        for (recipient, _) in &parities {
            for (sender, _) in &parities {
                let base = seal(&recipient.derive_pubkey(), None, &info, b"hi", &mut rng);
                assert_eq!(
                    open(recipient, None, &info, &base).as_deref(),
                    Some(&b"hi"[..])
                );
                assert_eq!(
                    open(recipient, Some(&sender.derive_pubkey()), &info, &base),
                    None
                );

                let auth = seal(
                    &recipient.derive_pubkey(),
                    Some(sender),
                    &info,
                    b"hi",
                    &mut rng,
                );
                assert_eq!(
                    open(recipient, Some(&sender.derive_pubkey()), &info, &auth).as_deref(),
                    Some(&b"hi"[..])
                );
                assert_eq!(open(recipient, None, &info, &auth), None);
            }
        }
    }

    /// The info binds the network, purpose and recipient address.
    #[test]
    fn an_envelope_opens_only_under_its_own_info() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(2);
        let recipient = key(0);
        let info = envelope_info("rscsv", Purpose::Message, &MailboxId([1u8; 32]));
        let sealed = seal(&recipient.derive_pubkey(), None, &info, b"x", &mut rng);
        for other in [
            envelope_info("tscsv", Purpose::Message, &MailboxId([1u8; 32])),
            envelope_info("rscsv", Purpose::List, &MailboxId([1u8; 32])),
            envelope_info("rscsv", Purpose::Message, &MailboxId([2u8; 32])),
        ] {
            assert_eq!(open(&recipient, None, &other, &sealed), None);
        }
        assert_eq!(open(&key(1), None, &info, &sealed), None);
    }

    #[test]
    fn mailbox_signatures_bind_every_field() {
        let k = key(0);
        let message = mailbox_message("https://c.example", "GET", "/abc", 100);
        let signature = sign(&k, &message);
        assert!(verify(&k.derive_pubkey(), &message, &signature));
        for other in [
            mailbox_message("https://d.example", "GET", "/abc", 100),
            mailbox_message("https://c.example", "DELETE", "/abc", 100),
            mailbox_message("https://c.example", "GET", "/abd", 100),
            mailbox_message("https://c.example", "GET", "/abc", 101),
            // A moved field boundary is a different preimage.
            mailbox_message("https://c.exampleG", "ET", "/abc", 100),
        ] {
            assert!(!verify(&k.derive_pubkey(), &other, &signature));
        }
        assert!(!verify(&key(1).derive_pubkey(), &message, &signature));

        let header = authorization(&[7u8; 64], 100, &signature);
        assert_eq!(
            parse_authorization(&header, 64),
            Some(([7u8; 64].to_vec(), 100, signature))
        );
        assert_eq!(parse_authorization(&header, 32), None);
        assert!(fresh(100 + MAILBOX_WINDOW_SECS, 100) && !fresh(101 + MAILBOX_WINDOW_SECS, 100));
    }

    /// The tagged hash and length prefixes are wire format: pinned.
    #[test]
    fn courier_hashes_are_pinned() {
        assert_eq!(
            hex::encode(mailbox_message("https://c.example", "GET", "/abc", 100)),
            "45a6d57118368ed0b5123423e62355957ba27f169203f1dab574892cae0441de"
        );
        assert_eq!(
            hex::encode(envelope_info("rscsv", Purpose::List, &MailboxId([1u8; 32]))),
            "517e6cfa4ad5fcca9ad62597807a7e3ec63e6a148d7d72e7b6e4bcd5697cec40"
        );
        let mut long = Vec::new();
        push_bigsize(&mut long, 0xfd);
        assert_eq!(long, [0xfd, 0x00, 0xfd]);
    }
}
