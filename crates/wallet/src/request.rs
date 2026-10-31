//! Payment requests: what a payee hands a payer, modelled on Taproot Assets
//! addresses — a bech32m string whose human-readable part names the network
//! and whose data is a TLV stream.
//!
//! ```text
//! tscsv1…   = bech32m(hrp, tlv*)
//! tlv       = type ‖ length ‖ value      (type, length: BigSize)
//! 0 version   u8, required (0)
//! 2 address   32 bytes, required: the payee's diversified address
//! 3 courier   UTF-8 http(s) URL: where the payer delivers the coin proof
//! 5 amount    u64 big-endian: absent means the payer chooses
//! 7 memo      UTF-8
//! 9 reply     UTF-8 Delta Chat invite link: where the payer's chat wallet
//!             delivers the coin proof when no courier is named
//! 11 chat     UTF-8 Delta Chat address of the payee, for a bridge to relay
//!             the coin proof to their in-chat wallet
//! 13 key      32 bytes, the issuer's messaging public key (x-only)
//! 15 sig      64 bytes, BIP340 signature by `key` over H(all records but 15)
//! ```
//!
//! Types appear in strictly increasing order, at most once each. As in
//! Lightning and Taproot Assets, an unknown even type is refused and an
//! unknown odd type skipped, so later versions can add optional fields. Every
//! request has exactly one encoding: non-minimal BigSize, out-of-order or
//! duplicate types and trailing bytes are refused. The bech32 90-character
//! limit does not apply (as in BOLT 11 and Taproot Assets); a request may be
//! up to bech32m's 1023 characters.

use std::fmt;

use bech32::primitives::decode::CheckedHrpstring;
use bech32::{Bech32m, Hrp};

use glass_core::resource::id::Address;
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
    /// Where the payer's chat wallet reaches the payee's: a Delta Chat invite
    /// link (`https://i.delta.chat/#…`). The chat wallet delivers the coin
    /// proof there when the request names no courier. Optional (odd type):
    /// a payer that does not know it skips it.
    pub reply: Option<String>,
    /// The payee's own Delta Chat address: where a bridge relays the coin
    /// proof when the payee's wallet runs inside their chat app rather than
    /// in a bot of its own. Optional (odd type).
    pub chat: Option<String>,
    /// The issuer's messaging public key (x-only, 32 bytes), when signed.
    pub key: Option<[u8; 32]>,
    /// A BIP340 signature by `key` over every other record
    /// ([`Self::signing_message`]), when signed. A payer that knows the
    /// payee's key can tell a request they issued from one a relay forged.
    pub sig: Option<[u8; 64]>,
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
const TYPE_REPLY: u64 = 9;
const REPLY_PREFIX: &str = "https://i.delta.chat/#";
const TYPE_CHAT: u64 = 11;
const TYPE_KEY: u64 = 13;
const TYPE_SIG: u64 = 15;

/// A Delta Chat address: one `@`, something on both sides, no whitespace.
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

fn utf8(value: &[u8], what: &'static str) -> Result<String, RequestError> {
    String::from_utf8(value.to_vec()).map_err(|_| RequestError::Malformed(what))
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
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
            reply: None,
            chat: None,
            key: None,
            sig: None,
        }
    }

    /// The bech32m string, lowercase.
    pub fn encode(&self) -> Result<String, RequestError> {
        let data = self.records(true)?;
        let hrp = Hrp::parse(self.chain.hrp()).expect("valid human-readable part");
        bech32::encode::<Bech32m>(hrp, &data).map_err(|_| RequestError::TooLong)
    }

    /// What a signature is over: the protocol hash of every record but the
    /// signature's own, so the chain prefix aside, any change to the request
    /// breaks it.
    pub fn signing_message(&self) -> Result<[u8; 32], RequestError> {
        Ok(glass_core::hash::hash_bytes(&self.records(false)?))
    }

    /// Sign with the issuer's messaging key: sets `key` and `sig`.
    pub fn sign(&mut self, key: &glass_core::resource::id::PrivateKey) -> Result<(), RequestError> {
        let keypair = secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &key.0);
        self.key = Some(
            secp256k1::XOnlyPublicKey::from_keypair(&keypair)
                .0
                .serialize(),
        );
        let message = secp256k1::Message::from_digest(self.signing_message()?);
        self.sig = Some(
            secp256k1::SECP256K1
                .sign_schnorr_no_aux_rand(&message, &keypair)
                .serialize(),
        );
        Ok(())
    }

    /// The messaging key that signed this request, when it carries a valid
    /// signature; `None` when unsigned or tampered with.
    pub fn verify(&self) -> Option<[u8; 32]> {
        let (key, sig) = (self.key?, self.sig?);
        let pubkey = secp256k1::XOnlyPublicKey::from_slice(&key).ok()?;
        let signature = secp256k1::schnorr::Signature::from_slice(&sig).ok()?;
        let message = secp256k1::Message::from_digest(self.signing_message().ok()?);
        secp256k1::SECP256K1
            .verify_schnorr(&signature, &message, &pubkey)
            .ok()
            .map(|()| key)
    }

    /// The TLV stream, with or without the signature record.
    fn records(&self, with_sig: bool) -> Result<Vec<u8>, RequestError> {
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
                return Err(RequestError::Malformed("chat is not a Delta Chat address"));
            }
            write_record(&mut data, TYPE_CHAT, chat.as_bytes());
        }
        if let Some(key) = &self.key {
            write_record(&mut data, TYPE_KEY, key);
        }
        if with_sig && let Some(sig) = &self.sig {
            write_record(&mut data, TYPE_SIG, sig);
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
                TYPE_REPLY => {
                    let reply = utf8(value, "reply is not UTF-8")?;
                    if !reply.starts_with(REPLY_PREFIX) {
                        return Err(RequestError::Malformed(
                            "reply is not a Delta Chat invite link",
                        ));
                    }
                    request.reply = Some(reply);
                }
                TYPE_CHAT => {
                    let chat = utf8(value, "chat is not UTF-8")?;
                    if !is_chat_address(&chat) {
                        return Err(RequestError::Malformed("chat is not a Delta Chat address"));
                    }
                    request.chat = Some(chat);
                }
                TYPE_KEY => {
                    request.key = Some(
                        value
                            .try_into()
                            .map_err(|_| RequestError::Malformed("key is not 32 bytes"))?,
                    );
                }
                TYPE_SIG => {
                    request.sig = Some(
                        value
                            .try_into()
                            .map_err(|_| RequestError::Malformed("sig is not 64 bytes"))?,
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
            reply: None,
            chat: None,
            key: None,
            sig: None,
        }
    }

    #[test]
    fn signed_requests_verify_and_tampering_shows() {
        use glass_core::resource::id::IDSeed;
        let key = IDSeed([9; 32]).message_privkey();
        let mut request = PaymentRequest {
            chat: Some("alice@nine.testrun.org".into()),
            courier: None,
            ..full()
        };
        assert_eq!(request.verify(), None, "unsigned");
        request.sign(&key).unwrap();
        let expected = request.key.unwrap();
        assert_eq!(request.verify(), Some(expected));
        // Survives the wire.
        let decoded = PaymentRequest::decode(&request.encode().unwrap()).unwrap();
        assert_eq!(decoded, request);
        assert_eq!(decoded.verify(), Some(expected));
        // Any change breaks it, including the amount a relay might raise.
        let mut tampered = decoded.clone();
        tampered.amount = Some(Value(2100));
        assert_eq!(tampered.verify(), None);
        let mut other_key = decoded;
        other_key.key = Some(
            IDSeed([8; 32])
                .message_privkey()
                .derive_pubkey()
                .0
                .serialize(),
        );
        assert_eq!(other_key.verify(), None);
        // The same seed always yields the same messaging key.
        assert_eq!(
            IDSeed([9; 32]).message_privkey().derive_pubkey(),
            key.derive_pubkey()
        );
    }

    const INVITE: &str =
        "https://i.delta.chat/#1234ABCD&v=3&i=xyz&s=abc&a=bot%40nine.testrun.org&n=Bob";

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

    #[test]
    fn requests_round_trip() {
        let with_reply = PaymentRequest {
            reply: Some(INVITE.into()),
            courier: None,
            ..full()
        };
        let with_chat = PaymentRequest {
            chat: Some("alice@nine.testrun.org".into()),
            courier: None,
            ..full()
        };
        for request in [
            full(),
            with_reply,
            with_chat,
            PaymentRequest::new(Chain::Main, Address([7; 32])),
        ] {
            let s = request.encode().unwrap();
            assert_eq!(PaymentRequest::decode(&s), Ok(request.clone()));
            assert_eq!(PaymentRequest::decode(&s.to_uppercase()), Ok(request));
        }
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
                    &records(&[(0, &[0]), (2, address), (9, b"https://example.org/x")]),
                ),
                RequestError::Malformed("reply is not a Delta Chat invite link"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[0]), (2, address), (11, b"not an address")]),
                ),
                RequestError::Malformed("chat is not a Delta Chat address"),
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
