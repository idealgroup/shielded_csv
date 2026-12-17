//! What wallets and couriers compute for each other: the signatures that
//! authorise mailbox access and backup uploads, the HPKE envelope every
//! courier message travels in, and the ML-KEM exchange that gives a contact
//! pair the key its envelopes are also sealed under (spec: Mailbox keys,
//! Courier messages).
//!
//! None of this is in a circuit, so the hashes are BIP340 tagged SHA-256
//! hashes ([`tagged_hash`]) rather than the protocol hash of
//! [`crate::hash`]. A length-prefixed field is its BigSize length followed by
//! its bytes ([`push_prefixed`]).

use bitcoin::hashes::{Hash, HashEngine, sha256};
use bitcoin_hpke::{
    Deserializable, OpModeR, OpModeS, PskBundle, Serializable, aead::ChaCha20Poly1305,
    kdf::HkdfSha256, kem::SecpK256HkdfSha256,
};
use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport};
use ml_kem::{DecapsulationKey768, EncapsulationKey768};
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

/// Tag of [`introduction_key`].
pub const TAG_INTRODUCTION_KEY: &str = "scsv/introduction-key";
/// Tag of [`contact_key`], and the HPKE `psk_id` of every envelope sealed
/// under a pre-shared key.
pub const TAG_CONTACT_KEY: &str = "scsv/contact-key";

/// The envelope version this implementation seals and opens courier
/// messages and attributions under.
pub const ENVELOPE_VERSION: u8 = 1;
/// The envelope version of a courier's list response, which did not change
/// with the messages: a wallet lists its mailboxes at a courier of either
/// build.
pub const LIST_VERSION: u8 = 0;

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
/// `H_env(len ‖ hrp ‖ version ‖ purpose ‖ mailbox_R)`, where the version is
/// [`LIST_VERSION`] for a list response and [`ENVELOPE_VERSION`] otherwise.
pub fn envelope_info(hrp: &str, purpose: Purpose, recipient: &MailboxId) -> [u8; 32] {
    let mut preimage = Vec::new();
    push_prefixed(&mut preimage, hrp.as_bytes());
    preimage.push(match purpose {
        Purpose::List => LIST_VERSION,
        Purpose::Message | Purpose::Attribution => ENVELOPE_VERSION,
    });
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

/// A key a contact pair shares, as HPKE takes it.
fn psk_bundle(psk: &[u8; 32]) -> PskBundle<'_> {
    PskBundle {
        psk,
        psk_id: TAG_CONTACT_KEY.as_bytes(),
    }
}

/// Seal `plaintext` to `recipient`'s key as `enc ‖ ct`: in anonymous mode
/// (HPKE base) when `sender` is `None`, else in authenticated mode (HPKE auth)
/// under the sender's key; with `psk`, a key the two share
/// ([`introduction_key`], [`contact_key`]), in the PSK variant of that mode,
/// which only a holder of that key seals or opens.
pub fn seal(
    recipient: &PublicKey,
    sender: Option<&PrivateKey>,
    psk: Option<&[u8; 32]>,
    info: &[u8; 32],
    plaintext: &[u8],
    rng: &mut impl rand::Rng,
) -> Vec<u8> {
    let keys = sender.map(|key| (kem_private(key), kem_public(&key.derive_pubkey())));
    let mode = match (keys, psk) {
        (None, None) => OpModeS::Base,
        (None, Some(psk)) => OpModeS::Psk(psk_bundle(psk)),
        (Some(keys), None) => OpModeS::Auth(keys),
        (Some(keys), Some(psk)) => OpModeS::AuthPsk(keys, psk_bundle(psk)),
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
/// `None`, else in authenticated mode from `sender`, and under `psk` if it
/// was sealed under one. `None` if it does not open so.
pub fn open(
    recipient: &PrivateKey,
    sender: Option<&PublicKey>,
    psk: Option<&[u8; 32]>,
    info: &[u8; 32],
    envelope: &[u8],
) -> Option<Vec<u8>> {
    if envelope.len() < ENC_BYTES {
        return None;
    }
    let (enc, ct) = envelope.split_at(ENC_BYTES);
    let enc = Encapped::from_bytes(enc).ok()?;
    let mode = match (sender, psk) {
        (None, None) => OpModeR::Base,
        (None, Some(psk)) => OpModeR::Psk(psk_bundle(psk)),
        (Some(key), None) => OpModeR::Auth(kem_public(key)),
        (Some(key), Some(psk)) => OpModeR::AuthPsk(kem_public(key), psk_bundle(psk)),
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

/// The length of an ML-KEM-768 encapsulation key.
pub const KEM_PUBLIC_BYTES: usize = 1184;
/// The length of an ML-KEM-768 ciphertext.
pub const KEM_CT_BYTES: usize = 1088;

/// The ML-KEM-768 key of an address ([`IDSeed::contact_kem_seed`]), which
/// its card carries and a contact pair agrees its key under.
///
/// [`IDSeed::contact_kem_seed`]: crate::resource::id::IDSeed::contact_kem_seed
pub struct ContactKemKey(DecapsulationKey768);

impl ContactKemKey {
    pub fn from_seed(seed: [u8; 64]) -> Self {
        Self(DecapsulationKey768::from_seed(seed.into()))
    }

    /// The encapsulation key, as it is sent: [`KEM_PUBLIC_BYTES`].
    pub fn public(&self) -> Vec<u8> {
        self.0.encapsulation_key().to_bytes().to_vec()
    }

    /// The secret `ct` holds for this key. `None` unless `ct` is
    /// [`KEM_CT_BYTES`]; a ciphertext made for another key gives a secret
    /// nobody else holds.
    pub fn decapsulate(&self, ct: &[u8]) -> Option<[u8; 32]> {
        Some(self.0.decapsulate(&ct.try_into().ok()?).into())
    }
}

/// A fresh secret for the holder of the encapsulation key `public`, as the
/// ciphertext to send it ([`KEM_CT_BYTES`]) and the secret. `None` if
/// `public` is no encapsulation key.
pub fn encapsulate(public: &[u8], rng: &mut impl rand::CryptoRng) -> Option<(Vec<u8>, [u8; 32])> {
    let key = EncapsulationKey768::new(&public.try_into().ok()?).ok()?;
    let (ct, secret) = key.encapsulate_with_rng(rng);
    Some((ct.to_vec(), secret.into()))
}

/// The key an introduction is sealed under:
///
/// ```text
/// H_intro(mailbox_C ‖ ek_C ‖ ct ‖ secret)
/// ```
///
/// where `card` is the mailbox of the card the introduction goes to,
/// `public` the ML-KEM key that card carries, and `ct` and `secret` the
/// introducer's encapsulation to it. Only the holder of that key and the
/// introducer derive it.
pub fn introduction_key(card: &MailboxId, public: &[u8], ct: &[u8], secret: &[u8; 32]) -> [u8; 32] {
    let mut preimage = Vec::with_capacity(64 + public.len() + ct.len());
    preimage.extend_from_slice(&card.0);
    preimage.extend_from_slice(public);
    preimage.extend_from_slice(ct);
    preimage.extend_from_slice(secret);
    tagged_hash(TAG_INTRODUCTION_KEY, &preimage)
}

/// The key a contact pair seals its messages under, the acceptance of the
/// introduction first:
///
/// ```text
/// H_contact(introduction_key ‖ mailbox_I ‖ ek_I ‖ ct ‖ secret)
/// ```
///
/// where `introducer` is the mailbox of the card the introduction carried,
/// `public` the ML-KEM key that card carries, and `ct` and `secret` the
/// acceptor's encapsulation to it. Deriving it takes the secret key of each
/// side's card.
pub fn contact_key(
    introduction_key: &[u8; 32],
    introducer: &MailboxId,
    public: &[u8],
    ct: &[u8],
    secret: &[u8; 32],
) -> [u8; 32] {
    let mut preimage = Vec::with_capacity(96 + public.len() + ct.len());
    preimage.extend_from_slice(introduction_key);
    preimage.extend_from_slice(&introducer.0);
    preimage.extend_from_slice(public);
    preimage.extend_from_slice(ct);
    preimage.extend_from_slice(secret);
    tagged_hash(TAG_CONTACT_KEY, &preimage)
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
    /// x-only form, in every mode, from both parities of sender; and an
    /// envelope opens in the mode it was sealed in, under the pre-shared key
    /// it was sealed under, and no other.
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
        let (psk, other_psk) = ([7u8; 32], [8u8; 32]);
        for (recipient, _) in &parities {
            for (sender, _) in &parities {
                let public = sender.derive_pubkey();
                let modes = [
                    (None, None),
                    (Some(sender), None),
                    (None, Some(&psk)),
                    (Some(sender), Some(&psk)),
                ];
                for (from, key) in modes {
                    let sealed = seal(
                        &recipient.derive_pubkey(),
                        from,
                        key,
                        &info,
                        b"hi",
                        &mut rng,
                    );
                    for (opener, opening_key) in [
                        (None, None),
                        (Some(&public), None),
                        (None, Some(&psk)),
                        (Some(&public), Some(&psk)),
                        (None, Some(&other_psk)),
                        (Some(&public), Some(&other_psk)),
                    ] {
                        let same = opener.is_some() == from.is_some() && opening_key == key;
                        assert_eq!(
                            open(recipient, opener, opening_key, &info, &sealed).as_deref(),
                            same.then_some(&b"hi"[..])
                        );
                    }
                }
            }
        }
    }

    /// Each side of a contact pair derives the pair's key from the other's
    /// ciphertext and its own secret key, and nobody holding neither does.
    #[test]
    fn a_contact_pair_agrees_its_key() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        let seed = IDSeed([3u8; 32]);
        let introducer = ContactKemKey::from_seed(seed.contact_kem_seed(1));
        let acceptor = ContactKemKey::from_seed(seed.contact_kem_seed(2));
        let (introducer_box, card) = (MailboxId([1u8; 32]), MailboxId([2u8; 32]));
        assert_eq!(introducer.public().len(), KEM_PUBLIC_BYTES);

        // The introducer encapsulates to the key of the card it found, the
        // acceptor to the key of the card the introduction carried.
        let (ct1, secret1) = encapsulate(&acceptor.public(), &mut rng).unwrap();
        assert_eq!(ct1.len(), KEM_CT_BYTES);
        let first = introduction_key(&card, &acceptor.public(), &ct1, &secret1);
        assert_eq!(
            introduction_key(
                &card,
                &acceptor.public(),
                &ct1,
                &acceptor.decapsulate(&ct1).unwrap()
            ),
            first
        );
        let (ct2, secret2) = encapsulate(&introducer.public(), &mut rng).unwrap();
        let whole = contact_key(
            &first,
            &introducer_box,
            &introducer.public(),
            &ct2,
            &secret2,
        );
        assert_eq!(
            contact_key(
                &first,
                &introducer_box,
                &introducer.public(),
                &ct2,
                &introducer.decapsulate(&ct2).unwrap()
            ),
            whole
        );

        // Another key's holder derives neither; a changed field is another
        // key.
        let other = ContactKemKey::from_seed(seed.contact_kem_seed(3));
        assert_ne!(other.decapsulate(&ct1).unwrap(), secret1);
        assert_ne!(other.decapsulate(&ct2).unwrap(), secret2);
        assert_ne!(
            introduction_key(&introducer_box, &acceptor.public(), &ct1, &secret1),
            first
        );
        assert_ne!(
            contact_key(&first, &card, &introducer.public(), &ct2, &secret2),
            whole
        );
        assert_ne!(
            contact_key(&first, &introducer_box, &other.public(), &ct2, &secret2),
            whole
        );
        assert_ne!(
            contact_key(
                &[0; 32],
                &introducer_box,
                &introducer.public(),
                &ct2,
                &secret2
            ),
            whole
        );

        // Neither a truncated ciphertext nor a truncated key is taken.
        assert_eq!(introducer.decapsulate(&ct2[1..]), None);
        assert!(encapsulate(&introducer.public()[1..], &mut rng).is_none());
    }

    /// The info binds the network, purpose and recipient address.
    #[test]
    fn an_envelope_opens_only_under_its_own_info() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(2);
        let recipient = key(0);
        let info = envelope_info("rscsv", Purpose::Message, &MailboxId([1u8; 32]));
        let sealed = seal(
            &recipient.derive_pubkey(),
            None,
            None,
            &info,
            b"x",
            &mut rng,
        );
        for other in [
            envelope_info("tscsv", Purpose::Message, &MailboxId([1u8; 32])),
            envelope_info("rscsv", Purpose::List, &MailboxId([1u8; 32])),
            envelope_info("rscsv", Purpose::Message, &MailboxId([2u8; 32])),
        ] {
            assert_eq!(open(&recipient, None, None, &other, &sealed), None);
        }
        assert_eq!(open(&key(1), None, None, &info, &sealed), None);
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
        // A list response's info is the one a courier of the build before
        // the envelope version changed seals under.
        assert_eq!(
            hex::encode(envelope_info("rscsv", Purpose::List, &MailboxId([1u8; 32]))),
            "517e6cfa4ad5fcca9ad62597807a7e3ec63e6a148d7d72e7b6e4bcd5697cec40"
        );
        assert_eq!(
            hex::encode(envelope_info(
                "rscsv",
                Purpose::Message,
                &MailboxId([1u8; 32])
            )),
            "db70f86cac24c3055c4e9112638b156d53c2060540393082eed13e47f4fbeb9c"
        );
        let mut long = Vec::new();
        push_bigsize(&mut long, 0xfd);
        assert_eq!(long, [0xfd, 0x00, 0xfd]);

        // So are an address's ML-KEM key, which the first key covers, and
        // the keys a pair derives.
        let kem = ContactKemKey::from_seed(IDSeed([3u8; 32]).contact_kem_seed(1));
        let first = introduction_key(&MailboxId([1u8; 32]), &kem.public(), &[4u8; 8], &[5u8; 32]);
        assert_eq!(
            hex::encode(first),
            "a2d2e4195dce5257961219c4b4fe50d84d8e9808ead99ee5bca8b0480f5813b1"
        );
        assert_eq!(
            hex::encode(contact_key(
                &first,
                &MailboxId([2u8; 32]),
                &kem.public(),
                &[6u8; 8],
                &[7u8; 32]
            )),
            "13015a3ffa00425e86b9916f4750760357c6b3df534dbca14f372296f036d3b9"
        );
    }
}
