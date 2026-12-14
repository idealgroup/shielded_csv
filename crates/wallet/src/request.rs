//! Payment requests: what a payee hands a payer, modelled on Taproot Assets
//! addresses — a bech32m string whose human-readable part names the network
//! and whose data is a TLV stream.
//!
//! ```text
//! tscsv1…   = bech32m(hrp, tlv*)
//! tlv       = type ‖ length ‖ value      (type, length: BigSize)
//! 0 version   u8, required (1)
//! 2 address   64 bytes, required: the mailbox opening Q ‖ b of the payee's
//!             address, Q x-only; the payer pays b and posts the handoff to
//!             the mailbox H_addr(Q, b)
//! 3 courier   UTF-8 URL, https (http for a loopback host only), no userinfo,
//!             query or fragment, in a courier's public-URL form (lowercase,
//!             no default port, a plain path): where the payer delivers
//!             the coin handoff
//! 5 amount    u64 big-endian, at most MAX_MONEY: absent means the payer
//!             chooses
//! 7 memo      UTF-8
//! 8 nonce     16 bytes, required, random: tells equal requests apart
//! 9 card      empty: the request is a contact card, which names no amount
//!             or memo; a wallet takes only a request marked so as a card
//! 10 signature 64 bytes, required: BIP340 by Q over the request hash
//! 12 network   32 bytes, required: the deployment NetworkId
//! 14 kem       1184 bytes: the ML-KEM-768 key of the address, under which
//!             a contact pair agrees its key; a wallet takes no card
//!             without it
//! 15 identity  32 bytes: the payee's account identity; present, a coin paid
//!             to the request with a note may pay the address that note
//!             derives under it (Address::of_note) in place of b
//! ```
//!
//! Types appear in strictly increasing order, at most once each. As in
//! Lightning and Taproot Assets, an unknown even type is refused and an
//! unknown odd type skipped, so later versions can add optional fields. Every
//! request has exactly one encoding, up to letter case: non-minimal BigSize,
//! out-of-order or duplicate types, trailing bytes, and bech32 padding that
//! is not zero or runs to a whole character are refused. All-uppercase reads
//! as the same request, as bech32 allows (for QR codes); mixed case is
//! refused, and [`encode`] writes lowercase. The bech32 90-character
//! limit does not apply (as in BOLT 11 and Taproot Assets); a request may be
//! up to bech32m's 1023 characters, and one that carries an ML-KEM key the
//! 1901 characters of that record longer. Past 1023 characters the checksum
//! no longer promises to catch a given number of errors; the signature,
//! which covers every record, refuses a damaged request all the same.
//!
//! The signature is by the key `Q` of the address the request pays, over
//! the **request hash** `H_req(s)` ([`PaymentRequest::request_hash`]), where
//! `s` is the network's human-readable part, length-prefixed, followed by
//! the bytes of the records in order without the signature. Unknown odd
//! records are covered, so a request keeps them ([`PaymentRequest::unknown`])
//! and re-encodes to the bytes that were signed. A request whose signature
//! does not verify is refused when read. The signature names no sender: it
//! shows that the owner of the paid address made the request with exactly
//! these fields.
//!
//! [`encode`]: PaymentRequest::encode

use std::fmt;

use bech32::primitives::decode::CheckedHrpstring;
use bech32::{Bech32m, Checksum, Hrp};

use glass_core::claim::sigil::Signature;
use glass_core::courier::{
    KEM_PUBLIC_BYTES, PublicUrl, TAG_REQUEST, push_prefixed, sign, tagged_hash, verify,
};
use glass_core::hash::Digest;
use glass_core::parameters::NetworkId;
use glass_core::resource::id::{Address, MailboxId, MailboxOpening, PrivateKey};
use glass_core::resource::value::Value;

/// The chain family named by the request's human-readable part.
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

/// A payment request: the payee's mailbox opening, a nonce and, once signed,
/// the payee's signature over everything else. Only [`Self::encode`] and
/// [`Self::request_hash`] need the signature to be there: a request a wallet
/// builds is unsigned until [`Self::signed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRequest {
    pub chain: Chain,
    pub network: NetworkId,
    pub opening: MailboxOpening,
    /// Where the payer delivers the coin handoff; without one the payer
    /// delivers it directly.
    pub courier: Option<String>,
    pub amount: Option<Value>,
    pub memo: Option<String>,
    pub nonce: [u8; 16],
    /// A contact card, not a request to pay: marked under the signature, so
    /// an any-amount request with no memo cannot pass for a card.
    pub card: bool,
    /// A card's ML-KEM key, that of its address
    /// ([`glass_core::courier::ContactKemKey`]): whoever introduces itself to
    /// the card encapsulates to it, so only the card's owner reads the
    /// introduction and derives the key the two then share. Every card a
    /// wallet makes carries one, and a wallet takes no card without it
    /// (`WalletService::card_refused`); a card kept from before cards
    /// carried one still reads, so the keyfile that holds it opens.
    pub kem: Option<Vec<u8>>,
    /// The payee's account identity, which opts the request in to
    /// note-derived coins: a coin paid to it with a note
    /// ([`crate::service::Recipient::note`]) pays
    /// [`Address::of_note`]`(identity, note)` in place of
    /// `opening.address()`. Signed with the rest; absent, the record is
    /// not written, so a request without it encodes as one from before it
    /// existed.
    pub identity: Option<Digest>,
    /// `opening.key`'s signature over [`Self::request_hash`].
    pub signature: Option<Signature>,
    /// Unrecognized odd record types and their bytes, kept under the signature
    /// for re-encoding. Courier, amount, memo, card and identity use their
    /// dedicated fields.
    pub unknown: Vec<(u64, Vec<u8>)>,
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
    /// A request for a different deployment of the same chain family.
    WrongDeployment {
        expected: NetworkId,
        found: NetworkId,
    },
    /// A version this wallet does not know.
    UnknownVersion(u8),
    /// An even type this wallet does not know.
    UnknownRequiredType(u64),
    /// A malformed TLV stream or field.
    Malformed(&'static str),
    /// The signature is not the mailbox key's over the request.
    BadSignature,
    /// Longer than a request may be.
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
            Self::WrongDeployment { expected, found } => write!(
                f,
                "the request is for deployment {found}, this wallet is on {expected}"
            ),
            Self::UnknownVersion(v) => write!(f, "unknown payment request version {v}"),
            Self::UnknownRequiredType(t) => {
                write!(
                    f,
                    "the request carries a required field this wallet does not know ({t})"
                )
            }
            Self::Malformed(why) => write!(f, "malformed payment request: {why}"),
            Self::BadSignature => write!(f, "the request's signature does not verify"),
            Self::TooLong => write!(f, "the payment request is too long"),
            Self::NoAmount => write!(f, "the request names no amount: give one"),
            Self::AmountMismatch { asked, given } => {
                write!(f, "the request asks for {}, not {}", asked.0, given.0)
            }
        }
    }
}

impl std::error::Error for RequestError {}

const VERSION: u8 = 1;
const TYPE_VERSION: u64 = 0;
const TYPE_ADDRESS: u64 = 2;
const TYPE_COURIER: u64 = 3;
const TYPE_AMOUNT: u64 = 5;
const TYPE_MEMO: u64 = 7;
const TYPE_NONCE: u64 = 8;
const TYPE_CARD: u64 = 9;
const TYPE_SIGNATURE: u64 = 10;
const TYPE_NETWORK: u64 = 12;
const TYPE_KEM: u64 = 14;
const TYPE_IDENTITY: u64 = 15;

/// The longest request without an ML-KEM key: bech32m's own limit.
const MAX_CHARS: usize = 1023;
/// What the ML-KEM key's record adds to a request: its type, its three-byte
/// length and the key, at five bits a character.
const KEM_CHARS: usize = ((4 + KEM_PUBLIC_BYTES) * 8).div_ceil(5);

/// Bech32m over a string as long as a card with its ML-KEM key.
enum LongBech32m {}

impl Checksum for LongBech32m {
    type MidstateRepr = <Bech32m as Checksum>::MidstateRepr;
    const CODE_LENGTH: usize = MAX_CHARS + KEM_CHARS;
    const CHECKSUM_LENGTH: usize = Bech32m::CHECKSUM_LENGTH;
    const GENERATOR_SH: [Self::MidstateRepr; 5] = Bech32m::GENERATOR_SH;
    const TARGET_RESIDUE: Self::MidstateRepr = Bech32m::TARGET_RESIDUE;
}

/// The longest encoding of a request, with an ML-KEM key or without.
fn max_chars(keyed: bool) -> usize {
    MAX_CHARS + if keyed { KEM_CHARS } else { 0 }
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

/// Whether `url` is a courier URL: https, or http for a loopback host, with
/// no credentials, query or fragment. A courier needs none of them, and a
/// payer should not send them on. It must also be in the one form a courier's
/// public URL takes ([`PublicUrl`]: lowercase, no default port, a plain path),
/// since mailbox signatures cover its origin and path as written: a request
/// naming another spelling could be paid but never delivered.
pub(crate) fn is_courier_url(url: &str) -> bool {
    use std::net::IpAddr;

    if PublicUrl::parse(url).is_err() {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }),
        _ => false,
    };
    scheme_ok
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Refuse an amount above [`MAX_MONEY`](glass_core::parameters::MAX_MONEY),
/// which no coin can pay. Bounded so, every amount a wallet holds fits the JS
/// number a front end reads it as (exact to 2^53 - 1): one that did not would
/// fail the whole list it is in. Checked by [`PaymentRequest::signed`], and
/// by the service before it issues an address to sign one on, so a refused
/// amount uses up none.
pub(crate) fn check_amount(amount: Option<Value>) -> Result<(), RequestError> {
    if amount.is_some_and(|amount| !amount.in_range()) {
        return Err(RequestError::Malformed(
            "amount is above the maximum amount of money",
        ));
    }
    Ok(())
}

/// What a request is signed over: `H_req(len ‖ hrp ‖ records)`.
fn signing_hash(chain: Chain, records: &[u8]) -> [u8; 32] {
    let mut s = Vec::new();
    push_prefixed(&mut s, chain.hrp().as_bytes());
    s.extend_from_slice(records);
    tagged_hash(TAG_REQUEST, &s)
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

    /// An unsigned request for `opening` with no courier, amount or memo.
    pub fn new(chain: Chain, network: NetworkId, opening: MailboxOpening, nonce: [u8; 16]) -> Self {
        Self {
            chain,
            network,
            opening,
            courier: None,
            amount: None,
            memo: None,
            nonce,
            card: false,
            kem: None,
            identity: None,
            signature: None,
            unknown: Vec::new(),
        }
    }

    /// The address a coin paid to this request pays: with a note at a
    /// request that carries the payee's identity, the one that note derives
    /// ([`Address::of_note`]); otherwise the request's own,
    /// `opening.address()`.
    pub fn address_for(&self, note: Option<&[u8]>) -> Address {
        match (self.identity, note) {
            (Some(identity), Some(note)) => Address::of_note(&identity, note),
            _ => self.opening.address(),
        }
    }

    /// The courier mailbox of the address this request asks to be paid at
    /// ([`MailboxOpening::mailbox`]); a coin pays `self.opening.address()`.
    pub fn mailbox(&self) -> MailboxId {
        self.opening.mailbox()
    }

    /// This request signed by `key`, which must be the key of its address,
    /// for an amount of at most
    /// [`MAX_MONEY`](glass_core::parameters::MAX_MONEY).
    pub fn signed(&self, key: &PrivateKey) -> Result<Self, RequestError> {
        if key.derive_pubkey() != self.opening.key {
            return Err(RequestError::Malformed("not the key of the address"));
        }
        check_amount(self.amount)?;
        let signature = sign(key, &self.request_hash()?);
        Ok(Self {
            signature: Some(signature),
            ..self.clone()
        })
    }

    /// The records in type order, with or without the signature.
    fn records(&self, with_signature: bool) -> Result<Vec<u8>, RequestError> {
        let mut records = vec![
            (TYPE_VERSION, vec![VERSION]),
            (TYPE_ADDRESS, self.opening.to_bytes().to_vec()),
            (TYPE_NONCE, self.nonce.to_vec()),
            (TYPE_NETWORK, self.network.0.to_vec()),
        ];
        if let Some(courier) = &self.courier {
            if !is_courier_url(courier) {
                return Err(RequestError::Malformed("courier is not a courier URL"));
            }
            records.push((TYPE_COURIER, courier.as_bytes().to_vec()));
        }
        if let Some(amount) = self.amount {
            records.push((TYPE_AMOUNT, amount.0.to_be_bytes().to_vec()));
        }
        if let Some(memo) = &self.memo {
            records.push((TYPE_MEMO, memo.as_bytes().to_vec()));
        }
        if self.card {
            if self.amount.is_some() || self.memo.is_some() {
                return Err(RequestError::Malformed("a card names no amount or memo"));
            }
            records.push((TYPE_CARD, Vec::new()));
        }
        if let Some(kem) = &self.kem {
            if kem.len() != KEM_PUBLIC_BYTES {
                return Err(RequestError::Malformed("ML-KEM key is not 1184 bytes"));
            }
            records.push((TYPE_KEM, kem.clone()));
        }
        if let Some(identity) = &self.identity {
            records.push((TYPE_IDENTITY, identity.to_vec()));
        }
        for &(kind, _) in &self.unknown {
            match kind {
                TYPE_COURIER | TYPE_AMOUNT | TYPE_MEMO | TYPE_CARD | TYPE_IDENTITY => {
                    return Err(RequestError::Malformed("known type in unknown records"));
                }
                kind if kind % 2 == 0 => return Err(RequestError::UnknownRequiredType(kind)),
                _ => {}
            }
        }
        records.extend(self.unknown.iter().cloned());
        if with_signature {
            let signature = self
                .signature
                .ok_or(RequestError::Malformed("request is not signed"))?;
            records.push((TYPE_SIGNATURE, signature.0.serialize().to_vec()));
        }
        records.sort_by_key(|(kind, _)| *kind);
        if records.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(RequestError::Malformed("types out of order or repeated"));
        }
        let mut out = Vec::new();
        for (kind, value) in &records {
            write_record(&mut out, *kind, value);
        }
        Ok(out)
    }

    /// The request hash `H_req(s)`: what the signature is over, and what
    /// names the request. It does not need the signature to be present.
    pub fn request_hash(&self) -> Result<[u8; 32], RequestError> {
        Ok(signing_hash(self.chain, &self.records(false)?))
    }

    /// The bech32m string, lowercase; the request must be signed.
    pub fn encode(&self) -> Result<String, RequestError> {
        let data = self.records(true)?;
        let hrp = Hrp::parse(self.chain.hrp()).expect("valid human-readable part");
        bech32::encode::<LongBech32m>(hrp, &data)
            .ok()
            .filter(|text| text.len() <= max_chars(self.kem.is_some()))
            .ok_or(RequestError::TooLong)
    }

    /// Read a bech32m request, of any network, checking its signature and
    /// that its amount is at most
    /// [`MAX_MONEY`](glass_core::parameters::MAX_MONEY).
    pub fn decode(s: &str) -> Result<Self, RequestError> {
        let request = Self::decode_saved(s)?;
        check_amount(request.amount)?;
        Ok(request)
    }

    /// [`Self::decode`] for any amount: how a keyfile or backup reads the
    /// requests it holds ([`crate::contacts::Card`]). One saved before
    /// amounts were bounded may hold a request above
    /// [`MAX_MONEY`](glass_core::parameters::MAX_MONEY), and must still
    /// open; `Wallet::build` drops such requests
    /// ([`crate::contacts::Contacts::drop_unpayable_requests`]).
    pub(crate) fn decode_saved(s: &str) -> Result<Self, RequestError> {
        let checked = CheckedHrpstring::new::<LongBech32m>(s).map_err(|_| RequestError::Bech32)?;
        let chain =
            Chain::from_hrp(&checked.hrp().to_lowercase()).ok_or(RequestError::UnknownNetwork)?;
        // The characters carry five bits each and the request is whole
        // bytes, so the last character may hold up to four bits of padding.
        // Reading the bytes drops them, whatever they are: unless non-zero
        // padding, and a whole character of it, are refused, several strings
        // would read as one request.
        checked
            .validate_segwit_padding()
            .map_err(|_| RequestError::Malformed("padding is not minimal and zero"))?;
        let data: Vec<u8> = checked.byte_iter().collect();
        let mut rest = data.as_slice();
        let mut last = None;
        // The records the signature covers, as received.
        let mut covered = Vec::new();
        let (mut version, mut opening, mut nonce) = (None, None, None);
        let mut signature = None;
        let mut network = None;
        let (mut courier, mut amount, mut memo) = (None, None, None);
        let mut card = false;
        let mut kem = None;
        let mut identity = None;
        let mut unknown = Vec::new();
        while !rest.is_empty() {
            let start = rest;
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
            if kind != TYPE_SIGNATURE {
                covered.extend_from_slice(&start[..start.len() - rest.len()]);
            }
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
                    opening = Some(
                        <[u8; 64]>::try_from(value)
                            .ok()
                            .and_then(|bytes| MailboxOpening::from_bytes(&bytes).ok())
                            .ok_or(RequestError::Malformed("address is not an opening"))?,
                    );
                }
                TYPE_COURIER => {
                    let url = utf8(value, "courier is not UTF-8")?;
                    if !is_courier_url(&url) {
                        return Err(RequestError::Malformed("courier is not a courier URL"));
                    }
                    courier = Some(url);
                }
                TYPE_AMOUNT => {
                    let bytes: [u8; 8] = value
                        .try_into()
                        .map_err(|_| RequestError::Malformed("amount is not 8 bytes"))?;
                    amount = Some(Value(u64::from_be_bytes(bytes)));
                }
                TYPE_MEMO => memo = Some(utf8(value, "memo is not UTF-8")?),
                TYPE_CARD => {
                    if !value.is_empty() {
                        return Err(RequestError::Malformed("card record is not empty"));
                    }
                    card = true;
                }
                TYPE_NONCE => {
                    nonce = Some(
                        <[u8; 16]>::try_from(value)
                            .map_err(|_| RequestError::Malformed("nonce is not 16 bytes"))?,
                    );
                }
                TYPE_SIGNATURE => {
                    let parsed = secp256k1::schnorr::Signature::from_slice(value)
                        .map_err(|_| RequestError::Malformed("signature is not 64 bytes"))?;
                    signature = Some(Signature(parsed));
                }
                TYPE_IDENTITY => {
                    identity = Some(
                        <Digest>::try_from(value)
                            .map_err(|_| RequestError::Malformed("identity is not 32 bytes"))?,
                    );
                }
                TYPE_KEM => {
                    if value.len() != KEM_PUBLIC_BYTES {
                        return Err(RequestError::Malformed("ML-KEM key is not 1184 bytes"));
                    }
                    kem = Some(value.to_vec());
                }
                TYPE_NETWORK => {
                    network =
                        Some(NetworkId(value.try_into().map_err(|_| {
                            RequestError::Malformed("network ID is not 32 bytes")
                        })?));
                }
                kind if kind % 2 == 0 => return Err(RequestError::UnknownRequiredType(kind)),
                kind => unknown.push((kind, value.to_vec())),
            }
        }
        version.ok_or(RequestError::Malformed("no version"))?;
        let opening = opening.ok_or(RequestError::Malformed("no address"))?;
        let nonce = nonce.ok_or(RequestError::Malformed("no nonce"))?;
        let signature = signature.ok_or(RequestError::Malformed("no signature"))?;
        let network = network.ok_or(RequestError::Malformed("no network ID"))?;
        if s.len() > max_chars(kem.is_some()) {
            return Err(RequestError::TooLong);
        }
        if card && (amount.is_some() || memo.is_some()) {
            return Err(RequestError::Malformed("a card names no amount or memo"));
        }
        if !verify(&opening.key, &signing_hash(chain, &covered), &signature) {
            return Err(RequestError::BadSignature);
        }
        Ok(Self {
            chain,
            network,
            opening,
            courier,
            amount,
            memo,
            nonce,
            card,
            kem,
            identity,
            signature: Some(signature),
            unknown,
        })
    }

    /// Check the deployment and signature of a typed request before accepting
    /// it from a caller. The public terms can be edited before re-signing.
    pub fn verify_for(&self, chain: Chain, network: NetworkId) -> Result<(), RequestError> {
        self.check_scope(chain, network)?;
        let signature = self.signature.ok_or(RequestError::BadSignature)?;
        if !verify(&self.opening.key, &self.request_hash()?, &signature) {
            return Err(RequestError::BadSignature);
        }
        Ok(())
    }

    /// Check the deployment of a request whose signature was already checked.
    pub(crate) fn check_scope(&self, chain: Chain, network: NetworkId) -> Result<(), RequestError> {
        if self.chain != chain {
            return Err(RequestError::WrongNetwork {
                expected: chain,
                found: self.chain,
            });
        }
        if self.network != network {
            return Err(RequestError::WrongDeployment {
                expected: network,
                found: self.network,
            });
        }
        Ok(())
    }

    /// What a payer types or scans: a request for `chain` — optionally behind
    /// the `scsv:` link scheme, or `web+scsv:` as browser-registered links
    /// carry it. A bare address is no request: it has no key to check or
    /// encrypt to.
    pub fn parse(s: &str, chain: Chain, network: NetworkId) -> Result<Self, RequestError> {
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
        let request = Self::decode(s)?;
        request.check_scope(chain, network)?;
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::resource::id::IDSeed;

    const DEPLOYMENT: NetworkId = NetworkId([0x45; 32]);

    fn key(seed: u8) -> PrivateKey {
        IDSeed([seed; 32]).mailbox_key(0)
    }

    fn opening(seed: u8) -> MailboxOpening {
        MailboxOpening {
            key: key(seed).derive_pubkey(),
            binding: [0x22; 32],
        }
    }

    /// A request on seed 7's address with every field, signed by it.
    fn full() -> PaymentRequest {
        PaymentRequest {
            courier: Some("https://89.167.40.38/courier".into()),
            amount: Some(Value(21)),
            memo: Some("coffee".into()),
            ..PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0x33; 16])
        }
        .signed(&key(7))
        .unwrap()
    }

    fn bare() -> PaymentRequest {
        PaymentRequest::new(Chain::Local, DEPLOYMENT, opening(7), [0x44; 16])
            .signed(&key(7))
            .unwrap()
    }

    /// Re-encode `data` under `hrp` without any checks, to build invalid
    /// streams behind a valid checksum.
    fn raw(hrp: &str, data: &[u8]) -> String {
        bech32::encode::<LongBech32m>(Hrp::parse(hrp).unwrap(), data).unwrap()
    }

    fn records(records: &[(u64, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, value) in records {
            write_record(&mut out, *kind, value);
        }
        out
    }

    /// `records` plus a type 10 signature by `key` over them, computed here
    /// from the specification rather than by [`PaymentRequest`].
    fn sealed(chain: Chain, unsigned: &[(u64, &[u8])], key: &PrivateKey) -> String {
        let mut s = vec![chain.hrp().len() as u8];
        s.extend_from_slice(chain.hrp().as_bytes());
        let mut unsigned = unsigned.to_vec();
        unsigned.sort_by_key(|(kind, _)| *kind);
        s.extend_from_slice(&records(&unsigned));
        let signature = sign(key, &tagged_hash(TAG_REQUEST, &s)).0.serialize();
        let mut all = unsigned;
        all.push((TYPE_SIGNATURE, &signature));
        all.sort_by_key(|(kind, _)| *kind);
        raw(chain.hrp(), &records(&all))
    }

    fn opening_bytes(seed: u8) -> Vec<u8> {
        opening(seed).to_bytes().to_vec()
    }

    /// Records 0, 2, 8 and 12, the ones every request has.
    fn required<'a>(address: &'a [u8], nonce: &'a [u8]) -> Vec<(u64, &'a [u8])> {
        vec![
            (0, &[VERSION]),
            (2, address),
            (8, nonce),
            (12, &DEPLOYMENT.0),
        ]
    }

    /// Regression pins. The bech32m layer and the records were checked
    /// against an independent bech32m decoder; the signatures are
    /// deterministic (BIP340 without auxiliary randomness), so those bytes
    /// are computed by this code.
    #[test]
    fn encodings_are_pinned() {
        assert_eq!(
            bare().encode().unwrap(),
            "rscsv1qqqszqjq8zh3de00hrjhak5av3zcqq477myypzk35jnwva633sd65dr2qgkjyg3zyg\
             3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsgzpzyg3zyg3zyg3zyg3zyg3zyg3\
             zq5sxqz9dfk670mf7ptmv9glw69a9vx3hc0rktnkhe8sa0d656tpaf3wdpa8uk678u23cjra\
             wqfrkjg8thhjvmn9z5h3hygw2xsxswrkeuvrpqg4z52329g4z52329g4z52329g4z52329g4\
             z52329g4z52329g4zs7amg85"
        );
        assert_eq!(
            full().encode().unwrap(),
            "tscsv1qqqszqjq8zh3de00hrjhak5av3zcqq477myypzk35jnwva633sd65dr2qgkjyg3zyg\
             3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsrr358garswvaz7tec8yhrzd3h9c\
             6rqt3n8qhkxmm4wf5k2us9pqqqqqqqqqqqq9g8qe3k7enxv4jssypnxvenxvenxvenxvenxv\
             enxvenpfq2ha9g6n6ntk4l9agdyd0k7q0de6y8hqeg6jm4n3allejz40jwvf2cfaaxfrva27\
             n9qwvaj02jghg0452z6dtvdwkzq89mdsx9309y6vxzq329g4z52329g4z52329g4z52329g4\
             z52329g4z52329g4z52329q0z5a7"
        );
    }

    /// The request hash is `H_req(len ‖ hrp ‖ records)` over the records
    /// without the signature, as the specification says.
    #[test]
    fn the_request_hash_covers_the_network_and_the_records() {
        let request = full();
        let address = opening_bytes(7);
        let amount = 21u64.to_be_bytes();
        let unsigned = records(&[
            (0, &[VERSION]),
            (2, &address),
            (3, b"https://89.167.40.38/courier"),
            (5, &amount),
            (7, b"coffee"),
            (8, &[0x33; 16]),
            (12, &DEPLOYMENT.0),
        ]);
        let mut s = vec![5];
        s.extend_from_slice(b"tscsv");
        s.extend_from_slice(&unsigned);
        assert_eq!(
            request.request_hash().unwrap(),
            tagged_hash("scsv/request", &s)
        );
        // The same records on another network are another request.
        let other = PaymentRequest {
            chain: Chain::Main,
            ..request.clone()
        };
        assert_ne!(
            other.request_hash().unwrap(),
            request.request_hash().unwrap()
        );
        let wrong_deployment = PaymentRequest {
            network: NetworkId([0x46; 32]),
            ..request.clone()
        };
        assert_ne!(wrong_deployment.request_hash(), request.request_hash());
        assert_eq!(
            wrong_deployment.verify_for(Chain::Test, wrong_deployment.network),
            Err(RequestError::BadSignature)
        );
        assert_eq!(
            PaymentRequest::parse(
                &request.encode().unwrap(),
                Chain::Test,
                wrong_deployment.network
            ),
            Err(RequestError::WrongDeployment {
                expected: wrong_deployment.network,
                found: DEPLOYMENT,
            })
        );
        // The signature is not part of it.
        assert_eq!(
            PaymentRequest {
                signature: None,
                ..request.clone()
            }
            .request_hash(),
            request.request_hash()
        );
        // The nonce tells otherwise equal requests apart.
        let again = PaymentRequest {
            nonce: [0x34; 16],
            ..request.clone()
        };
        assert_ne!(again.request_hash(), request.request_hash());
    }

    /// The payee's identity is an optional signed record, type 15: a
    /// request with it round-trips and is signed over it, so changing or
    /// dropping it breaks the signature; one without it is written with
    /// no such record, as it was before the record existed (the pinned
    /// encodings above); and the payer pays the address a note derives
    /// only where it is present.
    #[test]
    fn the_identity_is_an_optional_signed_record() {
        let identity = [0x5a; 32];
        let noted = PaymentRequest {
            identity: Some(identity),
            ..full()
        }
        .signed(&key(7))
        .unwrap();
        let s = noted.encode().unwrap();
        assert_eq!(PaymentRequest::decode(&s), Ok(noted.clone()));
        noted.verify_for(Chain::Test, DEPLOYMENT).unwrap();

        // Built from the specification: the record is in the signed bytes.
        let address = opening_bytes(7);
        let amount = 21u64.to_be_bytes();
        let mut unsigned = required(&address, &[0x33; 16]);
        unsigned.extend([
            (3, &b"https://89.167.40.38/courier"[..]),
            (5, &amount),
            (7, b"coffee"),
            (15, &identity),
        ]);
        assert_eq!(sealed(Chain::Test, &unsigned, &key(7)), s);

        // Another identity under the same signature, or none, is refused.
        let signature = noted.signature.unwrap().0.serialize();
        for changed in [Some(&[0x5b; 32][..]), None] {
            let mut all = required(&address, &[0x33; 16]);
            all.extend([
                (3, &b"https://89.167.40.38/courier"[..]),
                (5, &amount),
                (7, b"coffee"),
                (TYPE_SIGNATURE, &signature),
            ]);
            all.extend(changed.map(|identity| (15, identity)));
            all.sort_by_key(|(kind, _)| *kind);
            assert_eq!(
                PaymentRequest::decode(&raw("tscsv", &records(&all))),
                Err(RequestError::BadSignature)
            );
        }
        let tampered = PaymentRequest {
            identity: Some([0x5b; 32]),
            ..noted.clone()
        };
        assert_eq!(
            tampered.verify_for(Chain::Test, DEPLOYMENT),
            Err(RequestError::BadSignature)
        );
        assert_ne!(tampered.request_hash(), noted.request_hash());

        // Without it, the bytes of a request from before it: `full()`'s
        // pinned encoding, and no record 15.
        assert_eq!(full().identity, None);
        assert_eq!(
            PaymentRequest::decode(&full().encode().unwrap())
                .unwrap()
                .identity,
            None
        );

        // A malformed one, or one hidden among the unknown records, is
        // refused.
        let mut short = required(&address, &[0x33; 16]);
        short.push((15, &[0x5a; 31]));
        assert_eq!(
            PaymentRequest::decode(&sealed(Chain::Test, &short, &key(7))),
            Err(RequestError::Malformed("identity is not 32 bytes"))
        );
        let mut hidden = full();
        hidden.unknown.push((TYPE_IDENTITY, identity.to_vec()));
        assert_eq!(
            hidden.encode(),
            Err(RequestError::Malformed("known type in unknown records"))
        );

        // The address a noted coin pays.
        let note = b"what the payee needs".as_slice();
        assert_eq!(
            noted.address_for(Some(note)),
            Address::of_note(&identity, note)
        );
        assert_eq!(noted.address_for(None), noted.opening.address());
        assert_eq!(full().address_for(Some(note)), full().opening.address());
    }

    #[test]
    fn requests_round_trip() {
        for request in [
            full(),
            bare(),
            PaymentRequest::new(Chain::Main, DEPLOYMENT, opening(9), [1; 16])
                .signed(&key(9))
                .unwrap(),
        ] {
            let s = request.encode().unwrap();
            assert_eq!(PaymentRequest::decode(&s), Ok(request.clone()));
            assert_eq!(PaymentRequest::decode(&s.to_uppercase()), Ok(request));
        }
    }

    /// The same bytes under other bech32 padding are not the same request:
    /// non-zero padding bits, or a further character of padding, are refused
    /// though their checksums are good.
    #[test]
    fn padding_has_one_form() {
        use bech32::primitives::iter::{ByteIterExt, Fe32IterExt};
        use bech32::{Fe32, Hrp};

        let mut padded = 0;
        for request in [full(), bare()] {
            let hrp = Hrp::parse(request.chain.hrp()).unwrap();
            let text = |fes: Vec<Fe32>| -> String {
                fes.into_iter()
                    .with_checksum::<Bech32m>(&hrp)
                    .chars()
                    .collect()
            };
            let canonical = request.encode().unwrap();
            let data: Vec<u8> = CheckedHrpstring::new::<Bech32m>(&canonical)
                .unwrap()
                .byte_iter()
                .collect();
            let fes: Vec<Fe32> = data.iter().copied().bytes_to_fes().collect();
            assert_eq!(text(fes.clone()), canonical);

            // A further character of zeros: more padding than a character
            // can be, or with the bits before it a trailing zero byte.
            let mut longer = fes.clone();
            longer.push(Fe32::Q);
            assert!(PaymentRequest::decode(&text(longer)).is_err());

            // The padding bits of the last character set.
            let bits = (5 - data.len() * 8 % 5) % 5;
            if bits > 0 {
                padded += 1;
                let mut dirty = fes.clone();
                let last = dirty.pop().unwrap();
                dirty.push(Fe32::try_from(last.to_u8() | 1).unwrap());
                assert_eq!(
                    PaymentRequest::decode(&text(dirty)),
                    Err(RequestError::Malformed("padding is not minimal and zero"))
                );
            }
        }
        assert!(padded > 0, "no vector had padding bits");
    }

    /// A request is signed by the key of its own address, over all of it.
    #[test]
    fn only_the_mailbox_key_signs_a_request() {
        let address = opening_bytes(7);
        let nonce = [0x33; 16];
        let ok = sealed(Chain::Test, &required(&address, &nonce), &key(7));
        assert!(PaymentRequest::decode(&ok).is_ok());

        // Signed by another key, or a signature moved to other records.
        let forged = sealed(Chain::Test, &required(&address, &nonce), &key(8));
        assert_eq!(
            PaymentRequest::decode(&forged),
            Err(RequestError::BadSignature)
        );
        let redirected = sealed(Chain::Test, &required(&opening_bytes(8), &nonce), &key(7));
        assert_eq!(
            PaymentRequest::decode(&redirected),
            Err(RequestError::BadSignature)
        );

        // Each field, the network and an added record are covered.
        let signed = full();
        let tampered = [
            PaymentRequest {
                amount: Some(Value(22)),
                ..signed.clone()
            },
            PaymentRequest {
                chain: Chain::Main,
                ..signed.clone()
            },
            PaymentRequest {
                network: NetworkId([0x46; 32]),
                ..signed.clone()
            },
            PaymentRequest {
                courier: None,
                ..signed.clone()
            },
            PaymentRequest {
                memo: Some("tea".into()),
                ..signed.clone()
            },
            PaymentRequest {
                nonce: [0x34; 16],
                ..signed.clone()
            },
            PaymentRequest {
                unknown: vec![(13, b"later".to_vec())],
                ..signed.clone()
            },
        ];
        for request in tampered {
            assert_eq!(
                PaymentRequest::decode(&request.encode().unwrap()),
                Err(RequestError::BadSignature)
            );
        }

        // A wallet signs for its own mailbox key only, and an unsigned
        // request has no encoding.
        assert_eq!(
            PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0; 16]).signed(&key(8)),
            Err(RequestError::Malformed("not the key of the address"))
        );
        assert_eq!(
            PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0; 16]).encode(),
            Err(RequestError::Malformed("request is not signed"))
        );
    }

    #[test]
    fn known_optional_types_require_their_typed_fields() {
        let request = full();
        let mut hidden_courier = request.clone();
        let courier = hidden_courier.courier.take().unwrap();
        hidden_courier
            .unknown
            .push((TYPE_COURIER, courier.into_bytes()));
        let mut hidden_amount = request.clone();
        let amount = hidden_amount.amount.take().unwrap();
        hidden_amount
            .unknown
            .push((TYPE_AMOUNT, amount.0.to_be_bytes().to_vec()));
        let mut hidden_memo = request;
        let memo = hidden_memo.memo.take().unwrap();
        hidden_memo.unknown.push((TYPE_MEMO, memo.into_bytes()));

        // Keep the original signature while moving a signed field to `unknown`.
        let error = RequestError::Malformed("known type in unknown records");
        for request in [hidden_courier, hidden_amount, hidden_memo] {
            assert_eq!(
                request.verify_for(Chain::Test, DEPLOYMENT),
                Err(error.clone())
            );
            assert_eq!(request.encode(), Err(error.clone()));
            assert_eq!(request.signed(&key(7)), Err(error.clone()));
        }
    }

    /// An unknown odd record is skipped, but the signature covers it: it is
    /// kept, and the request re-encodes to the bytes that were signed.
    /// Changing it, or removing it, breaks the signature.
    #[test]
    fn unknown_odd_records_are_covered() {
        let address = opening_bytes(7);
        let nonce = [0x33; 16];
        let mut unsigned = required(&address, &nonce);
        unsigned.extend([(11, &[1; 32][..]), (13, b"later")]);
        let s = sealed(Chain::Test, &unsigned, &key(7));
        let request = PaymentRequest::decode(&s).unwrap();
        assert_eq!(
            request.unknown,
            [(11, vec![1; 32]), (13, b"later".to_vec())]
        );
        request.verify_for(Chain::Test, DEPLOYMENT).unwrap();
        assert_eq!(request.encode().unwrap(), s);

        let signature = request.signature.unwrap().0.serialize();
        for changed in [
            vec![(11, &[1; 32][..]), (13, b"sooner")],
            vec![(13, b"later")],
        ] {
            let mut all = required(&address, &nonce);
            all.extend(changed);
            all.push((TYPE_SIGNATURE, &signature));
            all.sort_by_key(|(kind, _)| *kind);
            assert_eq!(
                PaymentRequest::decode(&raw("tscsv", &records(&all))),
                Err(RequestError::BadSignature)
            );
        }
    }

    /// A card is marked by an empty type 9 record under the signature, so an
    /// any-amount request with no memo is not one, and a card names nothing
    /// to pay. It carries an ML-KEM key in a type 14 record, also under the
    /// signature.
    #[test]
    fn a_card_is_marked_and_names_no_amount_or_memo() {
        let card = PaymentRequest {
            courier: Some("https://89.167.40.38/courier".into()),
            card: true,
            kem: Some(vec![0x4b; KEM_PUBLIC_BYTES]),
            ..PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0x33; 16])
        }
        .signed(&key(7))
        .unwrap();
        let decoded = PaymentRequest::decode(&card.encode().unwrap()).unwrap();
        assert_eq!(decoded, card);
        assert!(decoded.card);
        assert_eq!(decoded.kem, Some(vec![0x4b; KEM_PUBLIC_BYTES]));

        // A card from before cards carried a key still reads, as the
        // keyfile that kept it must (a wallet takes none as a contact's:
        // `WalletService::card_refused`), and nobody changes the key a card
        // carries without the address key.
        let unkeyed = PaymentRequest {
            kem: None,
            ..card.clone()
        }
        .signed(&key(7))
        .unwrap();
        let read = PaymentRequest::decode(&unkeyed.encode().unwrap()).unwrap();
        assert!(read.card && read.kem.is_none());
        let other = PaymentRequest {
            kem: Some(vec![0x4c; KEM_PUBLIC_BYTES]),
            ..card.clone()
        };
        assert_eq!(
            PaymentRequest::decode(&other.encode().unwrap()),
            Err(RequestError::BadSignature)
        );
        assert!(
            !PaymentRequest::decode(&bare().encode().unwrap())
                .unwrap()
                .card
        );

        // The mark is covered by the signature: a request cannot be made a
        // card, nor a card a request, without the address key.
        for request in [
            PaymentRequest {
                card: false,
                ..card.clone()
            },
            PaymentRequest {
                card: true,
                kem: Some(vec![0x4b; KEM_PUBLIC_BYTES]),
                ..bare()
            },
        ] {
            assert_eq!(
                PaymentRequest::decode(&request.encode().unwrap()),
                Err(RequestError::BadSignature)
            );
        }

        let error = RequestError::Malformed("a card names no amount or memo");
        for request in [
            PaymentRequest {
                amount: Some(Value(1)),
                ..card.clone()
            },
            PaymentRequest {
                memo: Some("hi".into()),
                ..card.clone()
            },
        ] {
            assert_eq!(request.signed(&key(7)), Err(error.clone()));
        }
        let address = opening_bytes(7);
        let nonce = [0x33; 16];
        let amount = 1u64.to_be_bytes();
        let mut unsigned = required(&address, &nonce);
        unsigned.extend([(TYPE_AMOUNT, &amount[..]), (TYPE_CARD, &[][..])]);
        assert_eq!(
            PaymentRequest::decode(&sealed(Chain::Test, &unsigned, &key(7))),
            Err(error)
        );
        let mut unsigned = required(&address, &nonce);
        unsigned.push((TYPE_CARD, &[0]));
        assert_eq!(
            PaymentRequest::decode(&sealed(Chain::Test, &unsigned, &key(7))),
            Err(RequestError::Malformed("card record is not empty"))
        );
        let hidden = PaymentRequest {
            unknown: vec![(TYPE_CARD, Vec::new())],
            ..bare()
        };
        assert_eq!(
            hidden.encode(),
            Err(RequestError::Malformed("known type in unknown records"))
        );
    }

    /// The key is a whole ML-KEM-768 key, and only a request that carries
    /// one outgrows bech32m's 1023 characters, by that record alone.
    #[test]
    fn only_a_request_with_an_ml_kem_key_outgrows_bech32m() {
        let card = |path: usize, kem: Option<Vec<u8>>| {
            PaymentRequest {
                courier: Some(format!("https://courier.test/{}", "c".repeat(path))),
                card: true,
                kem,
                ..PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0x33; 16])
            }
            .signed(&key(7))
            .unwrap()
        };
        let kem = || Some(vec![0x4b; KEM_PUBLIC_BYTES]);
        // The longest courier path a card still encodes with.
        let longest = |kem: Option<Vec<u8>>| {
            (1..700)
                .rev()
                .find(|path| card(*path, kem.clone()).encode().is_ok())
                .unwrap()
        };
        let (unkeyed, keyed) = (longest(None), longest(kem()));
        assert!(card(unkeyed, None).encode().unwrap().len() <= 1023);
        assert_eq!(card(unkeyed + 1, None).encode(), Err(RequestError::TooLong));
        let text = card(keyed, kem()).encode().unwrap();
        assert!(text.len() > 2900 && text.len() <= 1023 + 1901);
        assert_eq!(card(keyed + 1, kem()).encode(), Err(RequestError::TooLong));
        assert_eq!(PaymentRequest::decode(&text), Ok(card(keyed, kem())));
        assert_eq!(
            PaymentRequest::decode(&text.to_uppercase()),
            Ok(card(keyed, kem()))
        );

        // One without the key is refused past 1023 characters when read,
        // whatever checksum it was written under.
        let address = opening_bytes(7);
        let nonce = [0x33; 16];
        let courier = format!("https://courier.test/{}", "c".repeat(unkeyed + 1));
        let mut unsigned = required(&address, &nonce);
        unsigned.extend([(TYPE_COURIER, courier.as_bytes()), (TYPE_CARD, &[][..])]);
        let long = sealed(Chain::Test, &unsigned, &key(7));
        assert!(long.len() > 1023);
        assert_eq!(PaymentRequest::decode(&long), Err(RequestError::TooLong));

        // A key of another length is none.
        let error = RequestError::Malformed("ML-KEM key is not 1184 bytes");
        let short = PaymentRequest {
            kem: Some(vec![0x4b; 32]),
            ..card(1, None)
        };
        assert_eq!(short.signed(&key(7)), Err(error.clone()));
        let mut unsigned = required(&address, &nonce);
        unsigned.extend([(TYPE_CARD, &[][..]), (TYPE_KEM, &[0x4b; 32][..])]);
        assert_eq!(
            PaymentRequest::decode(&sealed(Chain::Test, &unsigned, &key(7))),
            Err(error)
        );
    }

    /// A request asks at most the maximum money: one above it does not
    /// read, and a wallet does not sign one. A keyfile still reads it
    /// (`decode_saved`), for `Wallet::build` to drop.
    #[test]
    fn the_amount_is_at_most_the_maximum_money() {
        use glass_core::parameters::MAX_MONEY;
        let address = opening_bytes(7);
        let nonce = [0x33; 16];
        let asking = |amount: u64| {
            let amount = amount.to_be_bytes();
            let mut unsigned = required(&address, &nonce);
            unsigned.push((TYPE_AMOUNT, &amount));
            sealed(Chain::Test, &unsigned, &key(7))
        };
        let most = PaymentRequest::parse(&asking(MAX_MONEY), Chain::Test, DEPLOYMENT).unwrap();
        assert_eq!(most.amount, Some(Value(MAX_MONEY)));
        assert_eq!(most.signed(&key(7)), Ok(most.clone()));
        let error = RequestError::Malformed("amount is above the maximum amount of money");
        for amount in [MAX_MONEY + 1, 1 << 53, u64::MAX] {
            let s = asking(amount);
            assert_eq!(
                PaymentRequest::parse(&s, Chain::Test, DEPLOYMENT),
                Err(error.clone())
            );
            assert_eq!(
                PaymentRequest::decode_saved(&s).unwrap().amount,
                Some(Value(amount))
            );
            let over = PaymentRequest {
                amount: Some(Value(amount)),
                ..most.clone()
            };
            assert_eq!(over.signed(&key(7)), Err(error.clone()));
        }
    }

    #[test]
    fn parse_takes_links_and_checks_the_network() {
        let s = full().encode().unwrap();
        assert_eq!(
            PaymentRequest::parse(&format!("scsv:{s}"), Chain::Test, DEPLOYMENT),
            Ok(full())
        );
        assert_eq!(
            PaymentRequest::parse(&format!("web+scsv:{s}"), Chain::Test, DEPLOYMENT),
            Ok(full())
        );
        assert_eq!(
            PaymentRequest::parse(&s, Chain::Local, DEPLOYMENT),
            Err(RequestError::WrongNetwork {
                expected: Chain::Local,
                found: Chain::Test
            })
        );
        // A bare address carries no key: it is no request.
        assert_eq!(
            PaymentRequest::parse(&hex::encode([0xab; 32]), Chain::Local, DEPLOYMENT),
            Err(RequestError::Bech32)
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
    fn a_courier_is_an_https_or_loopback_url_without_credentials_query_or_fragment() {
        for courier in [
            "https://89.167.40.38/courier",
            "https://courier.example:8443",
            "http://127.0.0.1:8080",
            "http://localhost:3000/c",
            "http://[::1]:3000",
        ] {
            assert!(is_courier_url(courier), "{courier}");
        }
        for courier in [
            "ftp://x",
            "javascript:alert(1)",
            "https://",
            "http://courier.example",
            "http://89.167.40.38/courier",
            "http://user:pass@127.0.0.1",
            "https://user@host/courier",
            "https://host/courier#x",
            "https://host/courier#",
            "https://host/courier?x=1",
            "https://host/courier?",
            "https:// host",
            // Spellings a courier's public URL never takes: signed mailbox
            // access covers the origin and path as written.
            "https://Courier.example/c",
            "https://courier.example:443",
            "https://courier.example//c",
        ] {
            assert!(!is_courier_url(courier), "{courier}");
        }
        let request = PaymentRequest {
            courier: Some("https://user:pass@host".into()),
            ..PaymentRequest::new(Chain::Test, DEPLOYMENT, opening(7), [0; 16])
        };
        assert_eq!(
            request.request_hash(),
            Err(RequestError::Malformed("courier is not a courier URL"))
        );
    }

    #[test]
    fn invalid_requests_are_refused() {
        let address = opening_bytes(7);
        let address: &[u8] = &address;
        let nonce: &[u8] = &[0x33; 16];
        let k = key(7);
        let cases = [
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, address), (4, b"x"), (8, nonce)],
                    &k,
                ),
                RequestError::UnknownRequiredType(4),
            ),
            (
                sealed(Chain::Test, &[(0, &[0]), (2, address), (8, nonce)], &k),
                RequestError::UnknownVersion(0),
            ),
            (
                raw("tscsv", &records(&[(2, address), (0, &[VERSION])])),
                RequestError::Malformed("types out of order or repeated"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[VERSION]), (2, address), (2, address)]),
                ),
                RequestError::Malformed("types out of order or repeated"),
            ),
            (
                sealed(Chain::Test, &[(0, &[VERSION]), (8, nonce)], &k),
                RequestError::Malformed("no address"),
            ),
            (
                sealed(Chain::Test, &[(0, &[VERSION]), (2, address)], &k),
                RequestError::Malformed("no nonce"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, address), (8, nonce)],
                    &k,
                ),
                RequestError::Malformed("no network ID"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, address), (8, nonce), (12, &[0; 31])],
                    &k,
                ),
                RequestError::Malformed("network ID is not 32 bytes"),
            ),
            (
                raw("tscsv", &records(&required(address, nonce))),
                RequestError::Malformed("no signature"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, &[0xab; 32]), (8, nonce)],
                    &k,
                ),
                RequestError::Malformed("address is not an opening"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, &[0xff; 64]), (8, nonce)],
                    &k,
                ),
                RequestError::Malformed("address is not an opening"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, address), (8, &[0; 15])],
                    &k,
                ),
                RequestError::Malformed("nonce is not 16 bytes"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[(0, &[VERSION]), (2, address), (3, b"ftp://x"), (8, nonce)],
                    &k,
                ),
                RequestError::Malformed("courier is not a courier URL"),
            ),
            (
                sealed(
                    Chain::Test,
                    &[
                        (0, &[VERSION]),
                        (2, address),
                        (3, b"http://example.com"),
                        (8, nonce),
                    ],
                    &k,
                ),
                RequestError::Malformed("courier is not a courier URL"),
            ),
            (
                raw(
                    "tscsv",
                    &records(&[(0, &[VERSION]), (2, address), (8, nonce), (10, &[1; 63])]),
                ),
                RequestError::Malformed("signature is not 64 bytes"),
            ),
            (
                raw("tscsv", &[0, 1, VERSION, 2, 40, 0xab]),
                RequestError::Malformed("record longer than the request"),
            ),
            (
                raw("tscsv", &[0xfd, 0x00, 0x00, 1, 0]),
                RequestError::Malformed("non-minimal BigSize"),
            ),
            (
                raw("lnbc", &records(&required(address, nonce))),
                RequestError::UnknownNetwork,
            ),
            (
                bech32::encode::<bech32::Bech32>(
                    Hrp::parse("tscsv").unwrap(),
                    &records(&required(address, nonce)),
                )
                .unwrap(),
                RequestError::Bech32,
            ),
        ];
        for (s, expected) in cases {
            assert_eq!(PaymentRequest::decode(&s), Err(expected), "{s}");
        }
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
