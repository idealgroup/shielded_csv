//! Courier messages: what wallets send each other through couriers, sealed
//! in an HPKE envelope to the key of the recipient's address (spec: Courier
//! messages). The courier sees only the envelope.
//!
//! The plaintext is one [`CourierMessage`] in the wire encoding
//! ([`glass_core::wire`]): a variant tag, then its fields. A card or request
//! is carried as its bech32m text, which holds its own signature.

use glass_core::courier::{ENC_BYTES, Purpose, envelope_info, open, seal, tagged_hash};
use glass_core::hash::{Digest, hash_bytes};
use glass_core::parameters::NetworkId;
use glass_core::relations::coin::CoinHandoff;
use glass_core::resource::id::{Address, AddressOpening, PrivateKey, PublicKey};
use glass_core::wire;
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::request::PaymentRequest;

/// What a wallet sends another through a courier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CourierMessage {
    /// To a public card: the sender's card for the recipient, and a request
    /// for it to pay if the sender is asking. `attribution` is the sender's
    /// proof, under the key of that card, that it sent exactly these
    /// ([`seal_message`] makes it); a recipient accepts none that does not
    /// verify ([`verifies_introduction`]).
    Introduction {
        card: PaymentRequest,
        request: Option<Box<PaymentRequest>>,
        attribution: Vec<u8>,
    },
    /// A coin, with the evidence to credit it.
    Handoff { handoff: CoinHandoff },
    /// A payment request the recipient is asked to pay.
    Request { request: PaymentRequest },
    /// The request hash of a request its sender sent earlier.
    Cancel { request_hash: Digest },
    /// The sender's card for the recipient, and when it was sent.
    ContactUpdate { card: PaymentRequest, time: u64 },
    /// A base-mode handoff with a separate authenticated commitment to it.
    AttributedHandoff {
        handoff: CoinHandoff,
        attribution: Vec<u8>,
    },
    /// An acknowledgement of a durably applied contact-card rotation.
    CardRotationAck { address: Address, time: u64 },
    /// A handoff from a payer that is no contact, with the payer's card for
    /// the payee, and the payer's proof under that card's key that it sent
    /// exactly these ([`seal_message`] makes it, [`verifies_carried_card`]
    /// checks it).
    CardedHandoff {
        handoff: CoinHandoff,
        card: Box<PaymentRequest>,
        attribution: Vec<u8>,
    },
}

/// [`CourierMessage`] as it is encoded: cards and requests as their text.
#[derive(Serialize, Deserialize)]
enum Wire {
    Introduction {
        card: String,
        request: Option<String>,
        attribution: Vec<u8>,
    },
    Handoff {
        handoff: CoinHandoff,
    },
    Request {
        request: String,
    },
    Cancel {
        request_hash: Digest,
    },
    ContactUpdate {
        card: String,
        time: u64,
    },
    AttributedHandoff {
        handoff: CoinHandoff,
        attribution: Vec<u8>,
    },
    CardRotationAck {
        address: Address,
        time: u64,
    },
    CardedHandoff {
        handoff: CoinHandoff,
        card: String,
        attribution: Vec<u8>,
    },
}

impl CourierMessage {
    /// The message's wire encoding. `None` if a card or request it carries
    /// cannot be encoded (it is unsigned or too long).
    pub fn encode(&self) -> Option<Vec<u8>> {
        let text = |request: &PaymentRequest| request.encode().ok();
        Some(wire::encode(&match self {
            Self::Introduction {
                card,
                request,
                attribution,
            } => Wire::Introduction {
                card: text(card)?,
                request: match request {
                    Some(request) => Some(text(request)?),
                    None => None,
                },
                attribution: attribution.clone(),
            },
            Self::Handoff { handoff } => Wire::Handoff {
                handoff: handoff.clone(),
            },
            Self::Request { request } => Wire::Request {
                request: text(request)?,
            },
            Self::Cancel { request_hash } => Wire::Cancel {
                request_hash: *request_hash,
            },
            Self::ContactUpdate { card, time } => Wire::ContactUpdate {
                card: text(card)?,
                time: *time,
            },
            Self::AttributedHandoff {
                handoff,
                attribution,
            } => Wire::AttributedHandoff {
                handoff: handoff.clone(),
                attribution: attribution.clone(),
            },
            Self::CardRotationAck { address, time } => Wire::CardRotationAck {
                address: *address,
                time: *time,
            },
            Self::CardedHandoff {
                handoff,
                card,
                attribution,
            } => Wire::CardedHandoff {
                handoff: handoff.clone(),
                card: text(card)?,
                attribution: attribution.clone(),
            },
        }))
    }

    /// Read a message; `None` unless `bytes` are exactly one, with every
    /// card and request in it valid and signed.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let card = |text: &str| PaymentRequest::decode(text).ok();
        Some(match wire::decode_exact(bytes)? {
            Wire::Introduction {
                card: text,
                request,
                attribution,
            } => Self::Introduction {
                card: card(&text)?,
                request: match request {
                    Some(request) => Some(Box::new(card(&request)?)),
                    None => None,
                },
                attribution,
            },
            Wire::Handoff { handoff } => Self::Handoff { handoff },
            Wire::Request { request } => Self::Request {
                request: card(&request)?,
            },
            Wire::Cancel { request_hash } => Self::Cancel { request_hash },
            Wire::ContactUpdate { card: text, time } => Self::ContactUpdate {
                card: card(&text)?,
                time,
            },
            Wire::AttributedHandoff {
                handoff,
                attribution,
            } => Self::AttributedHandoff {
                handoff,
                attribution,
            },
            Wire::CardRotationAck { address, time } => Self::CardRotationAck { address, time },
            Wire::CardedHandoff {
                handoff,
                card: text,
                attribution,
            } => Self::CardedHandoff {
                handoff,
                card: Box::new(card(&text)?),
                attribution,
            },
        })
    }
}

/// Seal a message to its recipient. A handoff opens with just the receiving
/// key, including when it carries a separate authenticated attribution. An
/// introduction takes its attribution here, under `sender`, which must be
/// the key of the card it carries; with no sender it carries none.
pub fn seal_message(
    hrp: &str,
    to: &AddressOpening,
    sender: Option<&PrivateKey>,
    message: &CourierMessage,
) -> Option<Vec<u8>> {
    let mut rng = rand::make_rng::<rand::rngs::StdRng>();
    let address = to.address();
    let info = envelope_info(hrp, Purpose::Message, &address);
    if let (Some(sender), CourierMessage::Handoff { handoff }) = (sender, message) {
        let message = attributed_handoff(
            to,
            sender,
            &envelope_info(hrp, Purpose::Attribution, &address),
            handoff.clone(),
            &mut rng,
        );
        return Some(seal(&to.key, None, &info, &message.encode()?, &mut rng));
    }
    if let (
        Some(sender),
        CourierMessage::CardedHandoff {
            handoff,
            card,
            attribution: _,
        },
    ) = (sender, message)
    {
        let attribution = seal(
            &to.key,
            Some(sender),
            &envelope_info(hrp, Purpose::Attribution, &address),
            &carded_handoff_digest(handoff, card)?,
            &mut rng,
        );
        let message = CourierMessage::CardedHandoff {
            handoff: handoff.clone(),
            card: card.clone(),
            attribution,
        };
        return Some(seal(&to.key, None, &info, &message.encode()?, &mut rng));
    }
    if let (
        Some(sender),
        CourierMessage::Introduction {
            card,
            request,
            attribution: _,
        },
    ) = (sender, message)
    {
        let attribution = seal(
            &to.key,
            Some(sender),
            &envelope_info(hrp, Purpose::Attribution, &address),
            &introduction_digest(card, request.as_deref())?,
            &mut rng,
        );
        let message = CourierMessage::Introduction {
            card: card.clone(),
            request: request.clone(),
            attribution,
        };
        return Some(seal(&to.key, None, &info, &message.encode()?, &mut rng));
    }
    Some(seal(&to.key, sender, &info, &message.encode()?, &mut rng))
}

/// What an introduction's attribution commits to: its card and request.
fn introduction_digest(card: &PaymentRequest, request: Option<&PaymentRequest>) -> Option<Digest> {
    let text = |request: &PaymentRequest| request.encode().ok();
    let request = match request {
        Some(request) => Some(text(request)?),
        None => None,
    };
    Some(hash_bytes(&wire::encode(&(text(card)?, request))))
}

/// What a carded handoff's attribution commits to: its handoff and card.
fn carded_handoff_digest(handoff: &CoinHandoff, card: &PaymentRequest) -> Option<Digest> {
    Some(hash_bytes(&wire::encode(&(
        hash_bytes(&wire::encode(handoff)),
        card.encode().ok()?,
    ))))
}

/// Whether `attribution` shows that the holder of the key of `card` sent
/// this handoff to the mailbox `address`, with `card`.
pub fn verifies_carried_card(
    hrp: &str,
    address: Address,
    key: &PrivateKey,
    handoff: &CoinHandoff,
    card: &PaymentRequest,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &address);
    carded_handoff_digest(handoff, card).is_some_and(|digest| {
        open(key, Some(&card.opening.key), &info, attribution).is_some_and(|d| d == digest)
    })
}

/// Whether `attribution` shows that the holder of the key of `card` sent
/// this introduction, `card` and `request`, to the mailbox `address`.
pub fn verifies_introduction(
    hrp: &str,
    address: Address,
    key: &PrivateKey,
    card: &PaymentRequest,
    request: Option<&PaymentRequest>,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &address);
    introduction_digest(card, request).is_some_and(|digest| {
        open(key, Some(&card.opening.key), &info, attribution).is_some_and(|d| d == digest)
    })
}

/// Verify the optional attribution against the exact handoff and mailbox.
/// The caller chooses a sender key belonging to this mailbox's contact.
pub fn verifies_attribution(
    hrp: &str,
    address: Address,
    key: &PrivateKey,
    sender: &PublicKey,
    handoff: &CoinHandoff,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &address);
    verifies_handoff_attribution(&info, key, sender, handoff, attribution)
}

fn attributed_handoff(
    to: &AddressOpening,
    sender: &PrivateKey,
    info: &Digest,
    handoff: CoinHandoff,
    rng: &mut impl rand::Rng,
) -> CourierMessage {
    let attribution = seal(
        &to.key,
        Some(sender),
        info,
        &hash_bytes(&wire::encode(&handoff)),
        rng,
    );
    CourierMessage::AttributedHandoff {
        handoff,
        attribution,
    }
}

fn verifies_handoff_attribution(
    info: &Digest,
    key: &PrivateKey,
    sender: &PublicKey,
    handoff: &CoinHandoff,
    attribution: &[u8],
) -> bool {
    open(key, Some(sender), info, attribution)
        .is_some_and(|digest| digest == hash_bytes(&wire::encode(handoff)))
}

/// The message `envelope` holds for the wallet whose address key is `key`,
/// opened in anonymous mode when `sender` is `None`, else as authenticated
/// by that card key. `None` if it does not open so, or holds no message.
pub fn open_message(
    hrp: &str,
    opening: &AddressOpening,
    key: &PrivateKey,
    sender: Option<&PublicKey>,
    envelope: &[u8],
) -> Option<CourierMessage> {
    let info = envelope_info(hrp, Purpose::Message, &opening.address());
    CourierMessage::decode(&open(key, sender, &info, envelope)?)
}

const DIRECT_PREFIX: &str = "glass-handoff-v1:";
const SALT_BYTES: usize = 16;
const SELECTOR_BYTES: usize = 32;
const DIRECT_HEADER: usize = SALT_BYTES + SELECTOR_BYTES;
const MAX_CIPHERTEXT_BYTES: usize = 512 * 1024;
const MIN_CIPHERTEXT_BYTES: usize = ENC_BYTES + 16;

/// A recipient-sealed handoff for direct transfer as text. A fresh salt lets
/// the receiving wallet find its key without exposing a stable address.
/// Someone who already knows an address can test whether the selector is its.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedHandoff {
    salt: [u8; SALT_BYTES],
    selector: Digest,
    ciphertext: Vec<u8>,
}

impl DetachedHandoff {
    /// Largest text export, allowing a trailing CRLF after the encoded bytes.
    pub const MAX_TEXT_BYTES: usize =
        DIRECT_PREFIX.len() + 2 * (DIRECT_HEADER + MAX_CIPHERTEXT_BYTES) + 2;

    pub(crate) fn seal(
        network: NetworkId,
        to: &AddressOpening,
        sender: Option<&PrivateKey>,
        handoff: CoinHandoff,
    ) -> Option<Self> {
        let recipient = to.address();
        if handoff.coin().recipient != recipient {
            return None;
        }
        let mut rng = rand::make_rng::<rand::rngs::StdRng>();
        let salt = rng.random();
        let selector = direct_hash("scsv/direct-selector/v1", network, recipient, &salt);
        let info = direct_hash("scsv/direct-handoff/v1", network, recipient, &salt);
        let message = match sender {
            Some(sender) => attributed_handoff(
                to,
                sender,
                &direct_hash("scsv/direct-attribution/v1", network, recipient, &salt),
                handoff,
                &mut rng,
            ),
            None => CourierMessage::Handoff { handoff },
        };
        let plaintext = message.encode()?;
        if plaintext.len() > MAX_CIPHERTEXT_BYTES - MIN_CIPHERTEXT_BYTES {
            return None;
        }
        let ciphertext = seal(&to.key, None, &info, &plaintext, &mut rng);
        Some(Self {
            salt,
            selector,
            ciphertext,
        })
    }

    pub(crate) fn is_to(&self, network: NetworkId, address: Address) -> bool {
        direct_hash("scsv/direct-selector/v1", network, address, &self.salt) == self.selector
    }

    pub(crate) fn open(
        &self,
        network: NetworkId,
        address: Address,
        key: &PrivateKey,
    ) -> Option<(CoinHandoff, Option<Vec<u8>>)> {
        if !self.is_to(network, address) {
            return None;
        }
        let info = direct_hash("scsv/direct-handoff/v1", network, address, &self.salt);
        let (handoff, attribution) =
            match CourierMessage::decode(&open(key, None, &info, &self.ciphertext)?)? {
                CourierMessage::Handoff { handoff } => (handoff, None),
                CourierMessage::AttributedHandoff {
                    handoff,
                    attribution,
                } => (handoff, Some(attribution)),
                _ => return None,
            };
        (handoff.coin().recipient == address).then_some((handoff, attribution))
    }

    pub(crate) fn verifies_attribution(
        &self,
        network: NetworkId,
        recipient: Address,
        key: &PrivateKey,
        sender: &PublicKey,
        handoff: &CoinHandoff,
        attribution: &[u8],
    ) -> bool {
        let info = direct_hash("scsv/direct-attribution/v1", network, recipient, &self.salt);
        verifies_handoff_attribution(&info, key, sender, handoff, attribution)
    }
}

fn direct_hash(tag: &str, network: NetworkId, address: Address, salt: &[u8; SALT_BYTES]) -> Digest {
    let mut preimage = [0; 32 + 32 + SALT_BYTES];
    preimage[..32].copy_from_slice(&network.0);
    preimage[32..64].copy_from_slice(&address.0);
    preimage[64..].copy_from_slice(salt);
    tagged_hash(tag, &preimage)
}

impl std::fmt::Display for DetachedHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{DIRECT_PREFIX}{}{}{}",
            hex::encode(self.salt),
            hex::encode(self.selector),
            hex::encode(&self.ciphertext)
        )
    }
}

/// The text was not a supported detached handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetachedHandoffParseError;

impl std::fmt::Display for DetachedHandoffParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a sealed coin handoff is required: ask the sender to export it with deliver")
    }
}

impl std::error::Error for DetachedHandoffParseError {}

impl std::str::FromStr for DetachedHandoff {
    type Err = DetachedHandoffParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() > Self::MAX_TEXT_BYTES {
            return Err(DetachedHandoffParseError);
        }
        // A redirected CLI export includes one line ending. Keep the rest
        // of the framing exact for both file and text imports.
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        let encoded = text
            .strip_prefix(DIRECT_PREFIX)
            .ok_or(DetachedHandoffParseError)?;
        if !(2 * (DIRECT_HEADER + MIN_CIPHERTEXT_BYTES)
            ..=2 * (DIRECT_HEADER + MAX_CIPHERTEXT_BYTES))
            .contains(&encoded.len())
            || !encoded
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(DetachedHandoffParseError);
        }
        let bytes = hex::decode(encoded).map_err(|_| DetachedHandoffParseError)?;
        Ok(Self {
            salt: bytes[..SALT_BYTES].try_into().expect("checked size"),
            selector: bytes[SALT_BYTES..DIRECT_HEADER]
                .try_into()
                .expect("checked size"),
            ciphertext: bytes[DIRECT_HEADER..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Chain;
    use glass_core::claim::coin::{Coin, CoinAccumulatorRoot};
    use glass_core::ledger::{StateRoot, accumulator::Accumulator, mmr::MmrAccumulator};
    use glass_core::relations::coin::{CoinProof, CoinRelationProof};
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;

    fn card(n: u8) -> (PaymentRequest, PrivateKey) {
        let key = IDSeed([n; 32]).address_key(0);
        let opening = AddressOpening {
            key: key.derive_pubkey(),
            binding: [n; 32],
        };
        let request = PaymentRequest::new(
            Chain::Local,
            glass_core::parameters::NetworkId::unbound(),
            opening,
            [n; 16],
        )
        .signed(&key)
        .unwrap();
        (request, key)
    }

    fn handoff() -> CoinHandoff {
        let coin = Coin {
            identifier: [1; 32],
            recipient: card(1).0.address(),
            amount: Value(3),
            anchor: StateRoot::empty(),
        };
        let mut mmr = MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        CoinHandoff::Proof(Box::new(CoinProof {
            coin,
            index: 0,
            opening: mmr.inclusion_proof_as_of(0, 1).unwrap(),
            sent_root: CoinAccumulatorRoot(mmr.get_root()),
            sent_count: 1,
            anchor: StateRoot([3; 32]),
            uniqueness_window: glass_core::parameters::UNIQUENESS_WINDOW,
            proof: CoinRelationProof,
        }))
    }

    #[test]
    fn every_message_round_trips_and_nothing_else_reads_as_one() {
        let (card, _) = card(1);
        let messages = [
            CourierMessage::Introduction {
                card: card.clone(),
                request: Some(Box::new(card.clone())),
                attribution: vec![1, 2, 3],
            },
            CourierMessage::Handoff { handoff: handoff() },
            CourierMessage::Request {
                request: card.clone(),
            },
            CourierMessage::Cancel {
                request_hash: [9; 32],
            },
            CourierMessage::ContactUpdate {
                card: card.clone(),
                time: 1_700_000_000,
            },
            CourierMessage::CardRotationAck {
                address: card.address(),
                time: 1_700_000_000,
            },
            CourierMessage::AttributedHandoff {
                handoff: handoff(),
                attribution: vec![1, 2, 3],
            },
            CourierMessage::CardedHandoff {
                handoff: handoff(),
                card: Box::new(card.clone()),
                attribution: vec![4, 5],
            },
        ];
        for message in messages {
            let bytes = message.encode().unwrap();
            assert_eq!(CourierMessage::decode(&bytes), Some(message));
            let mut truncated = bytes.clone();
            truncated.pop();
            assert_eq!(CourierMessage::decode(&truncated), None);
            assert_eq!(CourierMessage::decode(&[bytes, vec![0]].concat()), None);
        }
        // An unsigned card is not sent, and a card whose text is changed is
        // not read.
        let unsigned = PaymentRequest::new(Chain::Local, card.network, card.opening, [1; 16]);
        assert_eq!(CourierMessage::Request { request: unsigned }.encode(), None);
        let mut forged = wire::encode(&Wire::Request {
            request: card.encode().unwrap(),
        });
        let last = forged.len() - 1;
        forged[last] = if forged[last] == b'q' { b'p' } else { b'q' };
        assert_eq!(CourierMessage::decode(&forged), None);
        assert_eq!(CourierMessage::decode(b"garbage"), None);
    }

    #[test]
    fn detached_handoff_text_requires_exact_framing() {
        let payload = "ab".repeat(DIRECT_HEADER + MIN_CIPHERTEXT_BYTES);
        let text = format!("{DIRECT_PREFIX}{payload}");
        let handoff = text.parse::<DetachedHandoff>().unwrap();
        for ending in ["", "\n", "\r\n"] {
            assert_eq!(
                format!("{text}{ending}")
                    .parse::<DetachedHandoff>()
                    .unwrap(),
                handoff
            );
        }
        for malformed in [
            format!("{DIRECT_PREFIX}{}", payload.to_ascii_uppercase()),
            format!(" {text}"),
            format!("\u{feff}{text}"),
            format!("{text}\u{00a0}"),
            format!("{text}\r"),
            format!("{text}\n\n"),
        ] {
            assert_eq!(
                malformed.parse::<DetachedHandoff>(),
                Err(DetachedHandoffParseError)
            );
        }
    }

    #[test]
    fn detached_handoffs_bind_the_recipient_and_network_and_hide_the_payload() {
        assert_eq!(
            hex::encode(direct_hash(
                "scsv/direct-handoff/v1",
                NetworkId([1; 32]),
                Address([2; 32]),
                &[3; 16],
            )),
            "8a77682e4c7501166d093d8fbdc234a8225991618c286cce5b2d313650dcaa87"
        );
        let (to, key) = card(1);
        let (_, sender) = card(2);
        let (other, other_key) = card(3);
        let network = NetworkId([1; 32]);
        let another_network = NetworkId([2; 32]);
        let handoff = handoff();
        assert!(DetachedHandoff::seal(network, &other.opening, None, handoff.clone()).is_none());

        let sealed =
            DetachedHandoff::seal(network, &to.opening, Some(&sender), handoff.clone()).unwrap();
        let again =
            DetachedHandoff::seal(network, &to.opening, Some(&sender), handoff.clone()).unwrap();
        assert_ne!(sealed.selector, again.selector);
        assert_ne!(sealed.ciphertext, again.ciphertext);

        let text = sealed.to_string();
        let parsed: DetachedHandoff = text.parse().unwrap();
        assert_eq!(parsed, sealed);
        assert!(text.parse::<CoinHandoff>().is_err());
        assert!(handoff.to_string().parse::<DetachedHandoff>().is_err());
        assert!(
            text.replacen("v1", "v2", 1)
                .parse::<DetachedHandoff>()
                .is_err()
        );
        assert!(parsed.open(network, to.address(), &other_key).is_none());
        assert!(parsed.open(another_network, to.address(), &key).is_none());
        assert!(parsed.open(network, other.address(), &other_key).is_none());

        let (opened, attribution) = parsed.open(network, to.address(), &key).unwrap();
        assert_eq!(opened, handoff);
        let attribution = attribution.unwrap();
        assert!(parsed.verifies_attribution(
            network,
            to.address(),
            &key,
            &sender.derive_pubkey(),
            &handoff,
            &attribution,
        ));
        assert!(!again.verifies_attribution(
            network,
            to.address(),
            &key,
            &sender.derive_pubkey(),
            &handoff,
            &attribution,
        ));

        let mut corrupted = parsed.clone();
        *corrupted.ciphertext.last_mut().unwrap() ^= 1;
        assert!(corrupted.open(network, to.address(), &key).is_none());
        corrupted = parsed;
        corrupted.selector = direct_hash(
            "scsv/direct-selector/v1",
            another_network,
            to.address(),
            &corrupted.salt,
        );
        assert!(
            corrupted
                .open(another_network, to.address(), &key)
                .is_none()
        );
    }

    #[test]
    fn attribution_binds_the_handoff_mailbox_and_contact_key() {
        let (recipient, key) = card(1);
        let (_, sender) = card(2);
        let (other, other_key) = card(3);
        let hrp = Chain::Local.hrp();
        let envelope = seal_message(
            hrp,
            &recipient.opening,
            Some(&sender),
            &CourierMessage::Handoff { handoff: handoff() },
        )
        .unwrap();
        let Some(CourierMessage::AttributedHandoff {
            handoff,
            attribution,
        }) = open_message(hrp, &recipient.opening, &key, None, &envelope)
        else {
            panic!("the recipient key opens the handoff");
        };

        let verifies = |address, sender: &PublicKey, handoff: &CoinHandoff| {
            verifies_attribution(hrp, address, &key, sender, handoff, &attribution)
        };
        let sender = sender.derive_pubkey();
        assert!(verifies(recipient.address(), &sender, &handoff));
        assert!(!verifies(other.address(), &sender, &handoff));
        assert!(!verifies(
            recipient.address(),
            &other_key.derive_pubkey(),
            &handoff
        ));
        let CoinHandoff::Proof(mut altered) = handoff else {
            unreachable!();
        };
        altered.coin.amount = Value(4);
        assert!(!verifies(
            recipient.address(),
            &sender,
            &CoinHandoff::Proof(altered)
        ));
    }

    /// A message opens only for its recipient, in the mode it was sealed in.
    #[test]
    fn an_envelope_opens_for_its_recipient_in_its_mode_only() {
        let (to, key) = card(1);
        let (_, other) = card(2);
        let message = CourierMessage::Cancel {
            request_hash: [9; 32],
        };
        let hrp = Chain::Local.hrp();
        let anonymous = seal_message(hrp, &to.opening, None, &message).unwrap();
        let open = |key: &PrivateKey, sender: Option<&PublicKey>, envelope: &[u8]| {
            open_message(hrp, &to.opening, key, sender, envelope)
        };
        assert_eq!(open(&key, None, &anonymous), Some(message.clone()));
        assert_eq!(open(&other, None, &anonymous), None);
        assert_eq!(open(&key, Some(&other.derive_pubkey()), &anonymous), None);
        let authenticated = seal_message(hrp, &to.opening, Some(&other), &message).unwrap();
        assert_eq!(open(&key, None, &authenticated), None);
        assert_eq!(
            open(&key, Some(&other.derive_pubkey()), &authenticated),
            Some(message)
        );
    }
}
