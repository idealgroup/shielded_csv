//! Payment requests: what a payee hands a payer, modelled on Taproot Assets
//! addresses — a bech32m string whose human-readable part names the network
//! and whose data is a TLV stream.
//!
//! ```text
//! tscsv1…   = bech32m(hrp, tlv*)
//! tlv       = type ‖ length ‖ value      (type, length: BigSize)
//! 0 version   u8, required (0)
//! 2 address   32 bytes, required: the payee's diversified address
//! 3 courier   UTF-8 http(s) URL, no userinfo or fragment: where the payer
//!             delivers the coin proof
//! 5 amount    u64 big-endian: absent means the payer chooses
//! 7 memo      UTF-8
//! ```
//!
//! Types 9 to 15 come in one of two layouts, by who made the request:
//!
//! ```text
//! a contact's request (the web wallet's contacts):
//! 9 key       32 bytes: an x-only contact key (a card's, or its signer's)
//! 11 signature 64 bytes: BIP340, by `key`, over the request without it
//!
//! a chat wallet's request (docs/chat-wallet.md, docs/telegram-wallet.md):
//! 9 reply     UTF-8 Delta Chat invite link: the bridge that reaches the
//!             payee's chat wallet
//! 11 chat     UTF-8 chat address of the payee, for a bridge to relay the
//!             coin proof to their in-chat wallet
//! 13 message key 32 bytes: the issuer's messaging public key (x-only)
//! 15 message sig 64 bytes: BIP340 by the message key over H(every record but 15)
//! ```
//!
//! The two layouts were added separately, both on 9 and 11, and requests of
//! both are in use, so a reader tells them apart by what records 9 and 11
//! hold: record 9 is a reply if it starts with the Delta Chat invite prefix
//! and a key otherwise; record 11 a chat address if it reads as one and a
//! signature otherwise; records 13 and 15 belong to the chat layout. A
//! request mixing the two is refused, and so is one this rule would read
//! back differently from how it was written.
//!
//! Types appear in strictly increasing order, at most once each. As in
//! Lightning and Taproot Assets, an unknown even type is refused and an
//! unknown odd type skipped, so later versions can add optional fields. Every
//! request has exactly one encoding: non-minimal BigSize, out-of-order or
//! duplicate types and trailing bytes are refused. The bech32 90-character
//! limit does not apply (as in BOLT 11 and Taproot Assets); a request may be
//! up to bech32m's 1023 characters.
//!
//! A contact card carries its wallet's contact key; a request a wallet sends
//! a contact carries the same key and its signature over [`request_message`]
//! of the request's bech32m text with no signature record, as [`encode`]
//! writes it: the network's human-readable part and every field this version
//! knows, the key included. Unknown odd records are not covered: a payer
//! re-encodes what it read, so a signature over a stream that carried them
//! does not verify here.
//!
//! [`request_message`]: glass_core::contact::request_message
//! [`encode`]: PaymentRequest::encode

use std::fmt;

use bech32::primitives::decode::CheckedHrpstring;
use bech32::{Bech32m, Hrp};

use glass_core::claim::sigil::Signature;
use glass_core::contact::{sign_request, verify_request};
use glass_core::resource::id::{Address, PrivateKey, PublicKey};
use glass_core::resource::value::Value;

/// The network a request is for, named by its human-readable part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chain {
    /// Bitcoin mainnet: `scsv`.
    Main,
    /// Mutinynet or another test network: `tscsv`.
    Test,
    /// A local, in-memory ledger: `rscsv`.
    Local,
}

impl Chain {
    pub fn hrp(self) -> &'static str {
        match self {
            Chain::Main => "scsv",
            Chain::Test => "tscsv",
            Chain::Local => "rscsv",
        }
    }

    fn from_hrp(hrp: &str) -> Option<Self> {
        [Chain::Main, Chain::Test, Chain::Local]
            .into_iter()
            .find(|c| c.hrp() == hrp)
    }
}

/// A payment request. Only `address` is required: a payer can pay a bare
/// address, choosing the amount and handing the coin proof over itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRequest {
    pub chain: Chain,
    pub address: Address,
    /// Where the payer delivers the coin proof; without one the payer hands
    /// it over some other way.
    pub courier: Option<String>,
    pub amount: Option<Value>,
    pub memo: Option<String>,
    /// On a contact card, the key its wallet signs the requests it sends
    /// with; on such a request, the key that signed it.
    pub key: Option<PublicKey>,
    /// `key`'s signature over the request without it ([`Self::signer`]).
    pub signature: Option<Signature>,
    /// Chat layout: where a payer's chat wallet reaches the payee's, the
    /// invite link (`https://i.delta.chat/#…`) of the bridge that serves
    /// them. Optional (odd type): a payer that does not know it skips it.
    pub reply: Option<String>,
    /// Chat layout: the payee's own chat address, where a bridge relays the
    /// coin proof when the payee's wallet runs inside their chat app.
    pub chat: Option<String>,
    /// Chat layout: the issuer's messaging public key (x-only), when signed
    /// ([`Self::sign_chat`]).
    pub message_key: Option<[u8; 32]>,
    /// Chat layout: a BIP340 signature by `message_key` over every other
    /// record ([`Self::chat_signing_message`]). A payer that knows the
    /// payee's key can tell a request they issued from one a relay forged.
    pub message_sig: Option<[u8; 64]>,
}

/// Why a request could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// Not bech32m, or a bad checksum.
    Bech32,
    /// A human-readable part that names no network.
    UnknownNetwork,
    /// A request for a different network than the wallet's.
    WrongNetwork { expected: Chain, found: Chain },
    /// A version this wallet does not know.
    UnknownVersion(u8),
    /// An even type this wallet does not know.
    UnknownRequiredType(u64),
    /// A malformed TLV stream or field.
    Malformed(&'static str),
    /// Too long for bech32m.
    TooLong,
    /// The request names no amount and the payer gave none.
    NoAmount,
    /// The payer's amount is not the one the request names.
    AmountMismatch { asked: Value, given: Value },
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bech32 => write!(f, "not a payment request: bad bech32m encoding or checksum"),
            Self::UnknownNetwork => write!(f, "not a payment request: unknown network prefix"),
            Self::WrongNetwork { expected, found } => write!(
                f,
                "the request is for the {} network, this wallet is on {}",
                found.hrp(),
                expected.hrp()
            ),
            Self::UnknownVersion(v) => write!(f, "unknown payment request version {v}"),
            Self::UnknownRequiredType(t) => {
                write!(
                    f,
                    "the request carries a required field this wallet does not know ({t})"
                )
            }
            Self::Malformed(why) => write!(f, "malformed payment request: {why}"),
            Self::TooLong => write!(f, "the payment request is too long"),
            Self::NoAmount => write!(f, "the request names no amount: give one"),
            Self::AmountMismatch { asked, given } => {
                write!(f, "the request asks for {}, not {}", asked.0, given.0)
            }
        }
    }
}

impl std::error::Error for RequestError {}

const VERSION: u8 = 0;
const TYPE_VERSION: u64 = 0;
const TYPE_ADDRESS: u64 = 2;
const TYPE_COURIER: u64 = 3;
const TYPE_AMOUNT: u64 = 5;
const TYPE_MEMO: u64 = 7;
const TYPE_KEY: u64 = 9;
const TYPE_SIGNATURE: u64 = 11;
// The chat layout's records (see the module docs).
const TYPE_REPLY: u64 = 9;
const REPLY_PREFIX: &str = "https://i.delta.chat/#";
const TYPE_CHAT: u64 = 11;
const TYPE_MESSAGE_KEY: u64 = 13;
const TYPE_MESSAGE_SIG: u64 = 15;

/// A chat address: one `@`, something on both sides, no whitespace.
fn is_chat_address(s: &str) -> bool {
    matches!(s.split_once('@'), Some((user, host)) if !user.is_empty() && host.contains('.'))
        && !s.chars().any(char::is_whitespace)
}

/// Lightning's BigSize: 1 byte below `0xfd`, else a marker and the value
/// big-endian in 2, 4 or 8 bytes.
fn write_bigsize(out: &mut Vec<u8>, v: u64) {
    match v {
        0..0xfd => out.push(v as u8),
        0xfd..=0xffff => {
            out.push(0xfd);
            out.extend_from_slice(&(v as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(0xfe);
            out.extend_from_slice(&(v as u32).to_be_bytes());
        }
        _ => {
            out.push(0xff);
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
}

/// Read a BigSize from the front of `bytes`, refusing any encoding longer
/// than the shortest.
fn read_bigsize(bytes: &mut &[u8]) -> Result<u64, RequestError> {
    let (&marker, rest) = bytes
        .split_first()
        .ok_or(RequestError::Malformed("truncated BigSize"))?;
    let (width, min) = match marker {
        0xfd => (2, 0xfd),
        0xfe => (4, 0x1_0000),
        0xff => (8, 0x1_0000_0000),
        _ => {
            *bytes = rest;
            return Ok(u64::from(marker));
        }
    };
    if rest.len() < width {
        return Err(RequestError::Malformed("truncated BigSize"));
    }
    let mut buf = [0u8; 8];
    buf[8 - width..].copy_from_slice(&rest[..width]);
    let v = u64::from_be_bytes(buf);
    if v < min {
        return Err(RequestError::Malformed("non-minimal BigSize"));
    }
    *bytes = &rest[width..];
    Ok(v)
}

fn write_record(out: &mut Vec<u8>, kind: u64, value: &[u8]) {
    write_bigsize(out, kind);
    write_bigsize(out, value.len() as u64);
    out.extend_from_slice(value);
}

/// Why a request with records of both layouts is refused.
const MIXED: &str = "a request is a contact's or a chat wallet's, not both";

fn utf8(value: &[u8], what: &'static str) -> Result<String, RequestError> {
    String::from_utf8(value.to_vec()).map_err(|_| RequestError::Malformed(what))
}

/// Whether `url` is an http(s) URL with no credentials and no fragment: a
/// courier needs neither, and a payer should not send either on.
fn is_http_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    })
}

impl PaymentRequest {
    /// What to pay this request, given the payer's own `amount` if any:
    /// the request's amount, which a given one must equal, or the given one
    /// when the request names none.
    pub fn amount_to_pay(&self, amount: Option<Value>) -> Result<Value, RequestError> {
        match (amount, self.amount) {
            (Some(given), Some(asked)) if given != asked => {
                Err(RequestError::AmountMismatch { asked, given })
            }
            (Some(amount), _) | (None, Some(amount)) => Ok(amount),
            (None, None) => Err(RequestError::NoAmount),
        }
    }

    /// A request for `address` alone.
    pub fn new(chain: Chain, address: Address) -> Self {
        Self {
            chain,
            address,
            courier: None,
            amount: None,
            memo: None,
            key: None,
            signature: None,
            reply: None,
            chat: None,
            message_key: None,
            message_sig: None,
        }
    }

    /// Whether this request is in the chat layout: it carries a record only
    /// that layout has.
    pub fn is_chat_layout(&self) -> bool {
        self.reply.is_some()
            || self.chat.is_some()
            || self.message_key.is_some()
            || self.message_sig.is_some()
    }

    /// What `message_sig` signs: the hash of every record but 15, in the
    /// chat layout.
    pub fn chat_signing_message(&self) -> Result<[u8; 32], RequestError> {
        Ok(glass_core::hash::hash_bytes(&self.records(false)?))
    }

    /// Sign this chat-layout request with the wallet's messaging key
    /// (`IDSeed::message_privkey`): `message_key` and `message_sig` set.
    /// Sign after setting the amount and message, since any later change
    /// breaks the signature.
    pub fn sign_chat(&mut self, key: &PrivateKey) -> Result<(), RequestError> {
        if self.key.is_some() || self.signature.is_some() {
            return Err(RequestError::Malformed(MIXED));
        }
        let keypair = secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &key.0);
        self.message_key = Some(
            secp256k1::XOnlyPublicKey::from_keypair(&keypair)
                .0
                .serialize(),
        );
        self.message_sig = None;
        let message = secp256k1::Message::from_digest(self.chat_signing_message()?);
        self.message_sig = Some(
            secp256k1::SECP256K1
                .sign_schnorr_no_aux_rand(&message, &keypair)
                .serialize(),
        );
        Ok(())
    }

    /// The messaging key that signed this chat-layout request, when its
    /// `message_sig` verifies over the rest; `None` for an unsigned or
    /// altered one.
    pub fn chat_signer(&self) -> Option<[u8; 32]> {
        let (key, sig) = (self.message_key?, self.message_sig?);
        let pubkey = secp256k1::XOnlyPublicKey::from_slice(&key).ok()?;
        let signature = secp256k1::schnorr::Signature::from_slice(&sig).ok()?;
        let message = secp256k1::Message::from_digest(self.chat_signing_message().ok()?);
        secp256k1::SECP256K1
            .verify_schnorr(&signature, &message, &pubkey)
            .ok()
            .map(|()| key)
    }

    /// This request signed by `key`, a wallet's contact key: carrying its
    /// public key and its signature over the request without one.
    pub fn signed(&self, key: &PrivateKey) -> Result<Self, RequestError> {
        let unsigned = Self {
            key: Some(key.derive_pubkey()),
            signature: None,
            ..self.clone()
        };
        let signature = sign_request(key, unsigned.encode()?.as_bytes());
        Ok(Self {
            signature: Some(signature),
            ..unsigned
        })
    }

    /// The key that signed this request: its `key`, when its `signature` by
    /// that key verifies over the request without it. Whoever made the
    /// request chose the key, so it names a sender only when it is the key
    /// on a contact card the payer saved.
    pub fn signer(&self) -> Option<PublicKey> {
        let (key, signature) = (self.key?, self.signature?);
        let unsigned = Self {
            signature: None,
            ..self.clone()
        }
        .encode()
        .ok()?;
        verify_request(&key, unsigned.as_bytes(), &signature).then_some(key)
    }

    /// The bech32m string, lowercase.
    pub fn encode(&self) -> Result<String, RequestError> {
        let data = self.records(true)?;
        let hrp = Hrp::parse(self.chain.hrp()).expect("valid human-readable part");
        bech32::encode::<Bech32m>(hrp, &data).map_err(|_| RequestError::TooLong)
    }

    /// The TLV stream, with or without the chat layout's signature.
    fn records(&self, with_message_sig: bool) -> Result<Vec<u8>, RequestError> {
        if self.is_chat_layout() && (self.key.is_some() || self.signature.is_some()) {
            return Err(RequestError::Malformed(MIXED));
        }
        let mut data = Vec::new();
        write_record(&mut data, TYPE_VERSION, &[VERSION]);
        write_record(&mut data, TYPE_ADDRESS, &self.address.to_bytes());
        if let Some(courier) = &self.courier {
            if !is_http_url(courier) {
                return Err(RequestError::Malformed("courier is not an http(s) URL"));
            }
            write_record(&mut data, TYPE_COURIER, courier.as_bytes());
        }
        if let Some(amount) = self.amount {
            write_record(&mut data, TYPE_AMOUNT, &amount.0.to_be_bytes());
        }
        if let Some(memo) = &self.memo {
            write_record(&mut data, TYPE_MEMO, memo.as_bytes());
        }
        if let Some(key) = self.key {
            write_record(&mut data, TYPE_KEY, &key.to_bytes());
        }
        if let Some(signature) = self.signature {
            write_record(&mut data, TYPE_SIGNATURE, signature.0.as_ref());
        }
        if let Some(reply) = &self.reply {
            if !reply.starts_with(REPLY_PREFIX) {
                return Err(RequestError::Malformed(
                    "reply is not a Delta Chat invite link",
                ));
            }
            write_record(&mut data, TYPE_REPLY, reply.as_bytes());
        }
        if let Some(chat) = &self.chat {
            if !is_chat_address(chat) {
                return Err(RequestError::Malformed("chat is not a chat address"));
            }
            write_record(&mut data, TYPE_CHAT, chat.as_bytes());
        }
        if let Some(key) = &self.message_key {
            write_record(&mut data, TYPE_MESSAGE_KEY, key);
        }
        if with_message_sig && let Some(sig) = &self.message_sig {
            write_record(&mut data, TYPE_MESSAGE_SIG, sig);
        }
        Ok(data)
    }

    /// Read a bech32m request, of any network.
    pub fn decode(s: &str) -> Result<Self, RequestError> {
        let checked = CheckedHrpstring::new::<Bech32m>(s).map_err(|_| RequestError::Bech32)?;
        let chain =
            Chain::from_hrp(&checked.hrp().to_lowercase()).ok_or(RequestError::UnknownNetwork)?;
        let data: Vec<u8> = checked.byte_iter().collect();
        let mut rest = data.as_slice();
        let mut last = None;
        let (mut version, mut address) = (None, None);
        let mut request = Self::new(chain, Address([0; 32]));
        while !rest.is_empty() {
            let kind = read_bigsize(&mut rest)?;
            if last.is_some_and(|last| kind <= last) {
                return Err(RequestError::Malformed("types out of order or repeated"));
            }
            last = Some(kind);
            let len = read_bigsize(&mut rest)?;
            let len = usize::try_from(len)
                .ok()
                .filter(|&len| len <= rest.len())
                .ok_or(RequestError::Malformed("record longer than the request"))?;
            let (value, tail) = rest.split_at(len);
            rest = tail;
            match kind {
                TYPE_VERSION => {
                    let &[v] = value else {
                        return Err(RequestError::Malformed("version is not one byte"));
                    };
                    if v != VERSION {
                        return Err(RequestError::UnknownVersion(v));
                    }
                    version = Some(v);
                }
                TYPE_ADDRESS => {
                    let bytes: [u8; 32] = value
                        .try_into()
                        .map_err(|_| RequestError::Malformed("address is not 32 bytes"))?;
                    address = Some(Address(bytes));
                }
                TYPE_COURIER => {
                    let courier = utf8(value, "courier is not UTF-8")?;
                    if !is_http_url(&courier) {
                        return Err(RequestError::Malformed("courier is not an http(s) URL"));
                    }
                    request.courier = Some(courier);
                }
                TYPE_AMOUNT => {
                    let bytes: [u8; 8] = value
                        .try_into()
                        .map_err(|_| RequestError::Malformed("amount is not 8 bytes"))?;
                    request.amount = Some(Value(u64::from_be_bytes(bytes)));
                }
                TYPE_MEMO => request.memo = Some(utf8(value, "memo is not UTF-8")?),
                // A reply link, in the chat layout; else a contact key.
                TYPE_REPLY if value.starts_with(REPLY_PREFIX.as_bytes()) => {
                    request.reply = Some(utf8(value, "reply is not UTF-8")?);
                }
                TYPE_KEY => {
                    let key = <[u8; 32]>::try_from(value)
                        .ok()
                        .and_then(|bytes| PublicKey::from_bytes(bytes).ok())
                        .ok_or(RequestError::Malformed("key is not an x-only public key"))?;
                    request.key = Some(key);
                }
                // A chat address, in the chat layout; else a signature.
                TYPE_CHAT if std::str::from_utf8(value).is_ok_and(is_chat_address) => {
                    request.chat = Some(utf8(value, "chat is not UTF-8")?);
                }
                TYPE_SIGNATURE => {
                    let signature = secp256k1::schnorr::Signature::from_slice(value)
                        .map_err(|_| RequestError::Malformed("signature is not 64 bytes"))?;
                    request.signature = Some(Signature(signature));
                }
                TYPE_MESSAGE_KEY => {
                    request.message_key = Some(
                        value
                            .try_into()
                            .map_err(|_| RequestError::Malformed("message key is not 32 bytes"))?,
                    );
                }
                TYPE_MESSAGE_SIG => {
                    request.message_sig = Some(
                        value
                            .try_into()
                            .map_err(|_| RequestError::Malformed("message sig is not 64 bytes"))?,
                    );
                }
                kind if kind % 2 == 0 => return Err(RequestError::UnknownRequiredType(kind)),
                _ => {}
            }
        }
        if version.is_none() {
            return Err(RequestError::Malformed("no version"));
        }
        request.address = address.ok_or(RequestError::Malformed("no address"))?;
        if request.is_chat_layout() && (request.key.is_some() || request.signature.is_some()) {
            return Err(RequestError::Malformed(MIXED));
        }
        Ok(request)
    }

    /// What a payer types or scans: a request for `chain` — optionally behind
    /// the `scsv:` link scheme, or `web+scsv:` as browser-registered links
    /// carry it — or a bare 64-hex address, read as a request with no
    /// courier, amount or memo.
    pub fn parse(s: &str, chain: Chain) -> Result<Self, RequestError> {
        let s = s.trim();
        let s = match s.split_once(':') {
            Some((scheme, rest))
                if scheme.eq_ignore_ascii_case("scsv")
                    || scheme.eq_ignore_ascii_case("web+scsv") =>
            {
                rest
            }
            _ => s,
        };
        if let Some(bytes) = hex::decode(s)
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
        {
            return Ok(Self::new(chain, Address(bytes)));
        }
        let request = Self::decode(s)?;
        if request.chain != chain {
            return Err(RequestError::WrongNetwork {
                expected: chain,
                found: request.chain,
            });
        }
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> PaymentRequest {
        PaymentRequest {
            chain: Chain::Test,
            address: Address([0xab; 32]),
            courier: Some("https://89.167.40.38/courier".into()),
            amount: Some(Value(21)),
            memo: Some("coffee".into()),
            key: None,
            signature: None,
            reply: None,
            chat: None,
            message_key: None,
            message_sig: None,
        }
    }

    const INVITE: &str =
        "https://i.delta.chat/#1234ABCD&v=3&i=xyz&s=abc&a=bot%40nine.testrun.org&n=Bob";

    /// A chat wallet's request: its owner's chat address and the bridge
    /// that reaches them.
    fn chat() -> PaymentRequest {
        PaymentRequest {
            courier: None,
            reply: Some(INVITE.into()),
            chat: Some("alice@nine.testrun.org".into()),
            ..full()
        }
    }

    fn contact_key(seed: u8) -> PrivateKey {
        glass_core::resource::id::IDSeed([seed; 32]).contact_key()
    }

    fn message_key(seed: u8) -> PrivateKey {
        glass_core::resource::id::IDSeed([seed; 32]).message_privkey()
    }

    fn chat_signed(seed: u8) -> PaymentRequest {
        let mut request = chat();
        request.sign_chat(&message_key(seed)).unwrap();
        request
    }

    /// Re-encode `data` under `hrp` without any checks, to build invalid
    /// streams behind a valid checksum.
    fn raw(hrp: &str, data: &[u8]) -> String {
        bech32::encode::<Bech32m>(Hrp::parse(hrp).unwrap(), data).unwrap()
    }

    fn records(records: &[(u64, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, value) in records {
            write_record(&mut out, *kind, value);
        }
        out
    }

    /// Vectors checked against BIP 350's reference bech32m encoder.
    #[test]
    fn encodings_are_pinned() {
        let bare = PaymentRequest::new(Chain::Local, Address([0x11; 32]));
        assert_eq!(
            bare.encode().unwrap(),
            "rscsv1qqqsqq3qzyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygszqsqdm"
        );
        assert_eq!(
            full().encode().unwrap(),
            "tscsv1qqqsqq3q4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4sx8rgw36\
             8que69uhnswfwxymrwt35xqhrxwp0vdhh2unfv4eq2zqqqqqqqqqqqq2swpnrdanxvet9hw9j5s"
        );
    }

    /// A signed request: `full()`'s encoding above, then the key of seed 7
    /// and its signature, which is deterministic (BIP340 without auxiliary
    /// randomness). Computed by this code, so a regression pin only.
    #[test]
    fn a_signed_request_is_pinned() {
        assert_eq!(
            full().signed(&contact_key(7)).unwrap().encode().unwrap(),
            "tscsv1qqqsqq3q4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4sx8rgw36\
             8que69uhnswfwxymrwt35xqhrxwp0vdhh2unfv4eq2zqqqqqqqqqqqq2swpnrdanxvet9pysrnq\
             s6zlxmll5xlrx4mpnr7mh3xhyryra7qf36zuy98nv29t0c9sctgzuzc0ceymq9zq82xxnhs38g6\
             8mypqzcqx3l58hm30p05e2uyv4gkgq8jy442v6hkpa3ql3djtweehv9xlzp2d60htpjh7dsx3p8\
             kq8k27500p"
        );
    }

    #[test]
    fn requests_round_trip() {
        let card = PaymentRequest {
            key: Some(contact_key(7).derive_pubkey()),
            ..full()
        };
        for request in [
            full(),
            card,
            full().signed(&contact_key(7)).unwrap(),
            chat(),
            PaymentRequest {
                reply: None,
                ..chat()
            },
            PaymentRequest {
                chat: None,
                ..chat()
            },
            chat_signed(7),
            PaymentRequest::new(Chain::Main, Address([7; 32])),
        ] {
            let s = request.encode().unwrap();
            assert_eq!(PaymentRequest::decode(&s), Ok(request.clone()));
            assert_eq!(PaymentRequest::decode(&s.to_uppercase()), Ok(request));
        }
    }

    #[test]
    fn only_a_valid_signature_names_its_signer() {
        let bob = contact_key(7);
        let mallory = contact_key(8);
        let signed = full().signed(&bob).unwrap();
        assert_eq!(signed.signer(), Some(bob.derive_pubkey()));
        // Read back from its text, it still verifies.
        let read = PaymentRequest::decode(&signed.encode().unwrap()).unwrap();
        assert_eq!(read.signer(), Some(bob.derive_pubkey()));
        // Unsigned, or a key with no signature: no signer.
        assert_eq!(full().signer(), None);
        let card = PaymentRequest {
            key: Some(bob.derive_pubkey()),
            ..full()
        };
        assert_eq!(card.signer(), None);
        // Bob's key on a request someone else signed, or on Bob's request
        // with another address: no signer.
        let forged = PaymentRequest {
            key: Some(bob.derive_pubkey()),
            ..full().signed(&mallory).unwrap()
        };
        assert_eq!(forged.signer(), None);
        let redirected = PaymentRequest {
            address: Address([0xcd; 32]),
            ..signed.clone()
        };
        assert_eq!(redirected.signer(), None);
        for changed in [
            PaymentRequest {
                amount: Some(Value(22)),
                ..signed.clone()
            },
            PaymentRequest {
                chain: Chain::Main,
                ..signed.clone()
            },
            PaymentRequest {
                courier: None,
                ..signed.clone()
            },
        ] {
            assert_eq!(changed.signer(), None);
        }
        // A request signed by its own key verifies, but as that key's: a
        // payer names it only when that is the key on a card it saved.
        let theirs = full().signed(&mallory).unwrap();
        assert_eq!(theirs.signer(), Some(mallory.derive_pubkey()));
        assert_ne!(theirs.signer(), card.key);
    }

    /// A chat wallet's request as the chat-demo build wrote it: reply and
    /// chat on 9 and 11, signed by the messaging key of seed 9 on 13 and 15.
    /// Computed by that build, so it pins what deployed chat wallets send.
    const CHAT_DEMO_REQUEST: &str = "tscsv1qqqsqq3q4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4s2zqqqqqqqqqqqq2swpnrdanxvet9p9xksar5wpen5te0dyhxgetvw3sjucmgv96z7ge3xgengs2zgdzzva3axvnxj0tc09azvueav93xxfnp843x7ap9xscxu6twv5h8getnw3e82m3wdaexwfnw84px7cstzeskc6trv4qxu6twv5h8getnw3e82m3wdaexwrfqdtucm9agn72x7e4wg5s06cne785gjtengffguevp78qkh0hjc5dq7sr02xuv6ra4mu73kr2s4k5h6hy2s5ks2n0gvukexz3gc3j9yjet6z7ge427umf9gtgzxt3vcn5g60sqjld9d9uhylnq8jfszck6ngu9gmadt96";

    #[test]
    fn a_chat_demo_request_reads_and_verifies() {
        let read = PaymentRequest::decode(CHAT_DEMO_REQUEST).unwrap();
        let expected = PaymentRequest {
            courier: None,
            ..chat()
        };
        assert_eq!(read.reply, expected.reply);
        assert_eq!(read.chat, expected.chat);
        assert_eq!((read.key, read.signature), (None, None));
        assert_eq!(
            read.chat_signer().map(hex::encode).as_deref(),
            Some("6af98d97a89f946f66ae4520fd6279f1e8892f3342528e6581f1c16bbef2c51a")
        );
        assert_eq!(
            read.message_key,
            Some(message_key(9).derive_pubkey().to_bytes())
        );
        // Written the same way here, byte for byte.
        let mut again = expected;
        again.sign_chat(&message_key(9)).unwrap();
        assert_eq!(again.encode().unwrap(), CHAT_DEMO_REQUEST);
    }

    #[test]
    fn only_a_valid_chat_signature_names_its_signer() {
        let signed = chat_signed(7);
        assert_eq!(
            signed.chat_signer(),
            Some(message_key(7).derive_pubkey().to_bytes())
        );
        assert_eq!(chat().chat_signer(), None);
        // The chat records are signed over too: a bridge cannot send a
        // payment's proof elsewhere by changing them.
        for changed in [
            PaymentRequest {
                chat: Some("mallory@nine.testrun.org".into()),
                ..signed.clone()
            },
            PaymentRequest {
                amount: Some(Value(22)),
                ..signed.clone()
            },
            PaymentRequest {
                message_key: Some(message_key(8).derive_pubkey().to_bytes()),
                ..signed.clone()
            },
        ] {
            assert_eq!(changed.chat_signer(), None);
        }
        // The messaging key is not the contact key: one never verifies as the
        // other.
        assert_ne!(
            message_key(7).derive_pubkey().to_bytes(),
            contact_key(7).derive_pubkey().to_bytes()
        );
    }

    /// The two layouts do not mix, written or read.
    #[test]
    fn a_request_is_in_one_layout() {
        let mixed = PaymentRequest {
            key: Some(contact_key(7).derive_pubkey()),
            ..chat()
        };
        assert_eq!(mixed.encode(), Err(RequestError::Malformed(MIXED)));
        let mut unsigned_chat = chat();
        unsigned_chat.signature = full().signed(&contact_key(7)).unwrap().signature;
        assert_eq!(
            unsigned_chat.sign_chat(&message_key(7)),
            Err(RequestError::Malformed(MIXED))
        );
        let address: &[u8] = &[0xab; 32];
        let key = contact_key(7).derive_pubkey().to_bytes();
        for stream in [
            // A contact key on 9, a chat address on 11.
            records(&[
                (0, &[0]),
                (2, address),
                (9, &key),
                (11, b"alice@nine.testrun.org"),
            ]),
            // A contact key on 9, a messaging key on 13.
            records(&[(0, &[0]), (2, address), (9, &key), (13, &key)]),
        ] {
            assert_eq!(
                PaymentRequest::decode(&raw("tscsv", &stream)),
                Err(RequestError::Malformed(MIXED))
            );
        }
    }

    #[test]
    fn chat_records_are_checked() {
        for (request, why) in [
            (
                PaymentRequest {
                    reply: Some("https://example.org/#x".into()),
                    ..chat()
                },
                "reply is not a Delta Chat invite link",
            ),
            (
                PaymentRequest {
                    chat: Some("not an address".into()),
                    ..chat()
                },
                "chat is not a chat address",
            ),
        ] {
            assert_eq!(request.encode(), Err(RequestError::Malformed(why)));
        }
        // Read back, a record 9 or 11 that is neither layout's is refused
        // as the contact layout's.
        let address: &[u8] = &[0xab; 32];
        for (kind, value, why) in [
            (
                9u64,
                &b"https://example.org/#x"[..],
                "key is not an x-only public key",
            ),
            (11, &b"alice"[..], "signature is not 64 bytes"),
            (13, &b"short"[..], "message key is not 32 bytes"),
            (15, &b"short"[..], "message sig is not 64 bytes"),
        ] {
            let s = raw("tscsv", &records(&[(0, &[0]), (2, address), (kind, value)]));
            assert_eq!(
                PaymentRequest::decode(&s),
                Err(RequestError::Malformed(why)),
                "{s}"
            );
        }
    }

    /// The key and signature are odd types above every field before them,
    /// so a parser that knows only types 0 to 7 skips them and reads the
    /// request they were added to.
    #[test]
    fn older_parsers_skip_the_key_and_signature() {
        let signed = full().signed(&contact_key(7)).unwrap().encode().unwrap();
        let data: Vec<u8> = CheckedHrpstring::new::<Bech32m>(&signed)
            .unwrap()
            .byte_iter()
            .collect();
        let mut rest = data.as_slice();
        let mut kept = Vec::new();
        let mut kinds = Vec::new();
        while !rest.is_empty() {
            let start = rest;
            let kind = read_bigsize(&mut rest).unwrap();
            let len = read_bigsize(&mut rest).unwrap() as usize;
            rest = &rest[len..];
            kinds.push(kind);
            if kind <= TYPE_MEMO {
                kept.extend_from_slice(&start[..start.len() - rest.len()]);
            }
        }
        assert_eq!(kinds, [0, 2, 3, 5, 7, 9, 11]);
        assert_eq!(raw("tscsv", &kept), full().encode().unwrap());
    }

    #[test]
    fn parse_takes_links_and_bare_addresses_and_checks_the_network() {
        let s = full().encode().unwrap();
        assert_eq!(
            PaymentRequest::parse(&format!("scsv:{s}"), Chain::Test),
            Ok(full())
        );
        assert_eq!(
            PaymentRequest::parse(&format!("web+scsv:{s}"), Chain::Test),
            Ok(full())
        );
        assert_eq!(
            PaymentRequest::parse(&hex::encode([0xab; 32]), Chain::Local),
            Ok(PaymentRequest::new(Chain::Local, Address([0xab; 32])))
        );
        assert_eq!(
            PaymentRequest::parse(&s, Chain::Local),
            Err(RequestError::WrongNetwork {
                expected: Chain::Local,
                found: Chain::Test
            })
        );
    }

    #[test]
    fn bigsize_is_minimal() {
        for (v, encoded) in [
            (0xfc, vec![0xfc]),
            (0xfd, vec![0xfd, 0x00, 0xfd]),
            (0xffff, vec![0xfd, 0xff, 0xff]),
            (0x1_0000, vec![0xfe, 0x00, 0x01, 0x00, 0x00]),
            (0x1_0000_0000, vec![0xff, 0, 0, 0, 1, 0, 0, 0, 0]),
        ] {
            let mut out = Vec::new();
            write_bigsize(&mut out, v);
            assert_eq!(out, encoded);
            assert_eq!(read_bigsize(&mut encoded.as_slice()), Ok(v));
        }
        for non_minimal in [
            vec![0xfd, 0x00, 0xfc],
            vec![0xfe, 0x00, 0x00, 0xff, 0xff],
            vec![0xff, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
        ] {
            assert_eq!(
                read_bigsize(&mut non_minimal.as_slice()),
                Err(RequestError::Malformed("non-minimal BigSize"))
            );
        }
    }

    #[test]
    fn a_courier_is_an_http_url_without_credentials_or_fragment() {
        for courier in [
            "https://89.167.40.38/courier",
            "http://127.0.0.1:8080",
            "http://localhost:3000/c?x=1",
        ] {
            assert!(is_http_url(courier), "{courier}");
        }
        for courier in [
            "ftp://x",
            "javascript:alert(1)",
            "https://",
            "http://user:pass@host",
            "http://user@host/courier",
            "https://host/courier#x",
            "https://host/courier#",
            "https:// host",
        ] {
            assert!(!is_http_url(courier), "{courier}");
        }
        let request = PaymentRequest {
            courier: Some("https://user:pass@host".into()),
            ..PaymentRequest::new(Chain::Test, Address([0xab; 32]))
        };
        assert_eq!(
            request.encode(),
            Err(RequestError::Malformed("courier is not an http(s) URL"))
        );
    }

    #[test]
    fn invalid_requests_are_refused() {
        let address: &[u8] = &[0xab; 32];
        let cases = [
            (
                raw("tscsv", &records(&[(0, &[0]), (2, address), (4, b"x")])),
                RequestError::UnknownRequiredType(4),
            ),
            (
                raw("tscsv", &records(&[(0, &[1]), (2, address)])),
                RequestError::UnknownVersion(1),
            ),
            (
                raw("tscsv", &records(&[(2, address), (0, &[0])])),
                RequestError::Malformed("types out of order or repeated"),
            ),
            (
                raw("tscsv", &records(&[(0, &[0]), (2, address), (2, address)])),
                RequestError::Malformed("types out of order or repeated"),
            ),
            (
                raw("tscsv", &records(&[(0, &[0])])),
                RequestError::Malformed("no address"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[0]), (2, address), (3, b"ftp://x")]),
                ),
                RequestError::Malformed("courier is not an http(s) URL"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[0]), (2, address), (9, &[0xff; 32])]),
                ),
                RequestError::Malformed("key is not an x-only public key"),
            ),
            (
                raw("tscsv", &records(&[(0, &[0]), (2, address), (9, &[2; 31])])),
                RequestError::Malformed("key is not an x-only public key"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[0]), (2, address), (11, &[1; 63])]),
                ),
                RequestError::Malformed("signature is not 64 bytes"),
            ),
            (
                raw("tscsv", &[0, 1, 0, 2, 40, 0xab]),
                RequestError::Malformed("record longer than the request"),
            ),
            (
                raw("tscsv", &[0xfd, 0x00, 0x00, 1, 0]),
                RequestError::Malformed("non-minimal BigSize"),
            ),
            (
                raw("lnbc", &records(&[(0, &[0]), (2, address)])),
                RequestError::UnknownNetwork,
            ),
            (
                bech32::encode::<bech32::Bech32>(
                    Hrp::parse("tscsv").unwrap(),
                    &records(&[(0, &[0]), (2, address)]),
                )
                .unwrap(),
                RequestError::Bech32,
            ),
        ];
        for (s, expected) in cases {
            assert_eq!(PaymentRequest::decode(&s), Err(expected), "{s}");
        }
        // An unknown odd type is skipped.
        let s = raw(
            "tscsv",
            &records(&[(0, &[0]), (2, address), (17, b"later")]),
        );
        assert_eq!(
            PaymentRequest::decode(&s),
            Ok(PaymentRequest::new(Chain::Test, Address([0xab; 32])))
        );
        // A flipped character breaks the checksum.
        let mut s = full().encode().unwrap().into_bytes();
        let i = s.len() - 3;
        s[i] = if s[i] == b'q' { b'p' } else { b'q' };
        assert_eq!(
            PaymentRequest::decode(std::str::from_utf8(&s).unwrap()),
            Err(RequestError::Bech32)
        );
    }
}
