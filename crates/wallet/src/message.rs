//! Courier messages: what wallets send each other through couriers, sealed
//! in an HPKE envelope to the key of the recipient's address (spec: Courier
//! messages). The courier sees only the envelope.
//!
//! The plaintext is one [`CourierMessage`] in the wire encoding
//! ([`glass_core::wire`]): a variant tag, then its fields. A card or request
//! is carried as its bech32m text, which holds its own signature.

use glass_core::claim::coin::CoinHandoff;
use glass_core::courier::{
    ENC_BYTES, KEM_CT_BYTES, Purpose, envelope_info, open, seal, tagged_hash,
};
use glass_core::hash::{Digest, Untagged, hash};
use glass_core::parameters::NetworkId;
use glass_core::relations::{AccountProver, Mock};
use glass_core::resource::id::{MailboxId, MailboxOpening, PrivateKey, PublicKey};
use glass_core::wire;
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::request::PaymentRequest;

/// What a wallet sends another through a courier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CourierMessage<P: AccountProver = Mock> {
    /// To a public card: the sender's card for the recipient, and a request
    /// for it to pay if the sender is asking. `attribution` is the sender's
    /// proof, under the key of that card, that it sent exactly these
    /// ([`seal_message`] makes it); a recipient accepts none that does not
    /// verify ([`verifies_introduction`]). Sealed behind the sender's
    /// encapsulation to the ML-KEM key of the card it goes to ([`keyed`]).
    Introduction {
        card: PaymentRequest,
        request: Option<Box<PaymentRequest>>,
        attribution: Vec<u8>,
    },
    /// A coin, with the evidence to credit it.
    Handoff { handoff: CoinHandoff<P> },
    /// A payment request the recipient is asked to pay.
    Request { request: PaymentRequest },
    /// The request hash of a request its sender sent earlier.
    Cancel { request_hash: Digest },
    /// The sender's card for the recipient, and when it was sent. The first
    /// one a contact sends is its acceptance of the recipient's introduction,
    /// sealed behind its encapsulation to the ML-KEM key of the card the
    /// introduction carried ([`keyed`]).
    ContactUpdate { card: PaymentRequest, time: u64 },
    /// A base-mode handoff with a separate authenticated commitment to it.
    AttributedHandoff {
        handoff: CoinHandoff<P>,
        attribution: Vec<u8>,
    },
    /// An acknowledgement of a durably applied contact-card rotation.
    CardRotationAck { mailbox: MailboxId, time: u64 },
    /// The request hash of a request the recipient sent the sender, which
    /// the sender dismissed.
    Decline { request_hash: Digest },
    /// A handoff from a payer that is no contact, with the payer's card for
    /// the payee, and the payer's proof under that card's key that it sent
    /// exactly these ([`seal_message`] makes it, [`verifies_carried_card`]
    /// checks it).
    CardedHandoff {
        handoff: CoinHandoff<P>,
        card: Box<PaymentRequest>,
        attribution: Vec<u8>,
    },
    /// A coin with a note from its payer to its payee
    /// ([`crate::service::Recipient::note`]), sealed with it: at most
    /// [`MAX_NOTE_BYTES`], opaque to the wallet.
    NotedHandoff {
        handoff: CoinHandoff<P>,
        note: Vec<u8>,
    },
}

/// The longest note a payer can send with a coin.
pub const MAX_NOTE_BYTES: usize = 2048;

/// [`CourierMessage`] as it is encoded: cards and requests as their text.
#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
enum Wire<P: AccountProver> {
    Introduction {
        card: String,
        request: Option<String>,
        attribution: Vec<u8>,
    },
    Handoff {
        handoff: CoinHandoff<P>,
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
        handoff: CoinHandoff<P>,
        attribution: Vec<u8>,
    },
    CardRotationAck {
        address: MailboxId,
        time: u64,
    },
    Decline {
        request_hash: Digest,
    },
    CardedHandoff {
        handoff: CoinHandoff<P>,
        card: String,
        attribution: Vec<u8>,
    },
    // Last, so the other variants keep their encodings.
    NotedHandoff {
        handoff: CoinHandoff<P>,
        note: Vec<u8>,
    },
}

impl<P: AccountProver> CourierMessage<P> {
    /// The message's wire encoding. `None` if a card or request it carries
    /// cannot be encoded (it is unsigned or too long).
    pub fn encode(&self) -> Option<Vec<u8>> {
        let text = |request: &PaymentRequest| request.encode().ok();
        Some(wire::encode(&match self {
            Self::Introduction {
                card,
                request,
                attribution,
            } => Wire::<P>::Introduction {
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
            Self::CardRotationAck { mailbox, time } => Wire::CardRotationAck {
                address: *mailbox,
                time: *time,
            },
            Self::Decline { request_hash } => Wire::Decline {
                request_hash: *request_hash,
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
            Self::NotedHandoff { handoff, note } => {
                if note.len() > MAX_NOTE_BYTES {
                    return None;
                }
                Wire::NotedHandoff {
                    handoff: handoff.clone(),
                    note: note.clone(),
                }
            }
        }))
    }

    /// Read a message; `None` unless `bytes` are exactly one, with every
    /// card and request in it valid and signed.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let card = |text: &str| PaymentRequest::decode(text).ok();
        Some(match wire::decode_exact::<Wire<P>>(bytes)? {
            Wire::Introduction {
                card: text,
                request,
                attribution,
            } => Self::Introduction {
                card: card(&text)?,
                request: match request {
                    Some(request) => Some(Box::new(PaymentRequest::decode(&request).ok()?)),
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
            Wire::CardRotationAck { address, time } => Self::CardRotationAck {
                mailbox: address,
                time,
            },
            Wire::Decline { request_hash } => Self::Decline { request_hash },
            Wire::CardedHandoff {
                handoff,
                card: text,
                attribution,
            } => Self::CardedHandoff {
                handoff,
                card: Box::new(card(&text)?),
                attribution,
            },
            Wire::NotedHandoff { handoff, note } if note.len() <= MAX_NOTE_BYTES => {
                Self::NotedHandoff { handoff, note }
            }
            Wire::NotedHandoff { .. } => return None,
        })
    }
}

/// Who seals a message, to authenticate it: the key of the sender's card
/// and the key it shares with the recipient: with a contact, the pair's
/// ([`glass_core::courier::contact_key`]), without which the contact opens
/// none; with the card an introduction goes to, the introduction's
/// ([`glass_core::courier::introduction_key`]).
#[derive(Clone)]
pub struct Sender {
    pub key: PrivateKey,
    pub shared: Option<[u8; 32]>,
}

impl Sender {
    /// A sender its recipient knows by the card it carries alone: a payer's
    /// that shares its card.
    pub fn card(key: PrivateKey) -> Self {
        Self { key, shared: None }
    }
}

/// Seal a message to its recipient. A handoff opens with just the receiving
/// key, including when it carries a separate authenticated attribution. An
/// introduction takes its attribution here, under `sender`, which must be
/// the key of the card it carries, and is sealed under the key `sender`
/// shares with the card it goes to, for the caller to send behind the
/// ciphertext that key derives from ([`keyed`]); with no sender it carries
/// none, and no wallet takes it.
pub fn seal_message(
    hrp: &str,
    to: &MailboxOpening,
    sender: Option<&Sender>,
    message: &CourierMessage,
) -> Option<Vec<u8>> {
    seal_message_for(hrp, to, sender, message)
}

/// [`seal_message`] for a message whose handoff `P` proved.
pub fn seal_message_for<P: AccountProver>(
    hrp: &str,
    to: &MailboxOpening,
    sender: Option<&Sender>,
    message: &CourierMessage<P>,
) -> Option<Vec<u8>> {
    let mut rng = rand::make_rng::<rand::rngs::StdRng>();
    let mailbox = to.mailbox();
    let info = envelope_info(hrp, Purpose::Message, &mailbox);
    let attribution = |digest: &Digest, sender: &Sender, rng: &mut rand::rngs::StdRng| {
        seal(
            &to.key,
            Some(&sender.key),
            sender.shared.as_ref(),
            &envelope_info(hrp, Purpose::Attribution, &mailbox),
            digest,
            rng,
        )
    };
    // The key the envelope itself is sealed under: an introduction's alone.
    let mut shared = None;
    let attributed = match (sender, message) {
        (Some(sender), CourierMessage::Handoff { handoff }) => {
            Some(CourierMessage::AttributedHandoff {
                handoff: handoff.clone(),
                attribution: attribution(&handoff_digest(handoff), sender, &mut rng),
            })
        }
        (
            Some(sender),
            CourierMessage::CardedHandoff {
                handoff,
                card,
                attribution: _,
            },
        ) => Some(CourierMessage::CardedHandoff {
            handoff: handoff.clone(),
            card: card.clone(),
            attribution: attribution(&carded_handoff_digest(handoff, card)?, sender, &mut rng),
        }),
        (
            Some(sender),
            CourierMessage::Introduction {
                card,
                request,
                attribution: _,
            },
        ) => {
            shared = sender.shared.as_ref();
            Some(CourierMessage::Introduction {
                card: card.clone(),
                request: request.clone(),
                attribution: attribution(
                    &introduction_digest(card, request.as_deref())?,
                    sender,
                    &mut rng,
                ),
            })
        }
        (Some(sender), message) => {
            return Some(seal(
                &to.key,
                Some(&sender.key),
                sender.shared.as_ref(),
                &info,
                &message.encode()?,
                &mut rng,
            ));
        }
        (None, _) => None,
    };
    Some(seal(
        &to.key,
        None,
        shared,
        &info,
        &attributed.as_ref().unwrap_or(message).encode()?,
        &mut rng,
    ))
}

/// `envelope` behind the ML-KEM ciphertext `ct` its recipient derives the
/// key it is sealed under from: an introduction, or its acceptance.
pub fn keyed(ct: &[u8], envelope: &[u8]) -> Vec<u8> {
    [ct, envelope].concat()
}

/// The ciphertext and the envelope of [`keyed`], if `envelope` is long
/// enough to be one.
pub fn split_keyed(envelope: &[u8]) -> Option<(&[u8], &[u8])> {
    envelope.split_at_checked(KEM_CT_BYTES)
}

/// What a handoff's attribution commits to.
fn handoff_digest<P: AccountProver>(handoff: &CoinHandoff<P>) -> Digest {
    hash(Untagged, &[&wire::encode(handoff)])
}

/// What an introduction's attribution commits to: its card and request.
fn introduction_digest(card: &PaymentRequest, request: Option<&PaymentRequest>) -> Option<Digest> {
    let text = |request: &PaymentRequest| request.encode().ok();
    let request = match request {
        Some(request) => Some(text(request)?),
        None => None,
    };
    Some(hash(Untagged, &[&wire::encode(&(text(card)?, request))]))
}

/// What a carded handoff's attribution commits to: its handoff and card.
fn carded_handoff_digest<P: AccountProver>(
    handoff: &CoinHandoff<P>,
    card: &PaymentRequest,
) -> Option<Digest> {
    Some(hash(
        Untagged,
        &[&wire::encode(&(
            handoff_digest(handoff),
            card.encode().ok()?,
        ))],
    ))
}

/// Whether `attribution` shows that the holder of the key of `card` sent
/// this handoff to the mailbox `mailbox`, with `card`.
pub fn verifies_carried_card<P: AccountProver>(
    hrp: &str,
    mailbox: MailboxId,
    key: &PrivateKey,
    handoff: &CoinHandoff<P>,
    card: &PaymentRequest,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &mailbox);
    carded_handoff_digest(handoff, card).is_some_and(|digest| {
        open(key, Some(&card.opening.key), None, &info, attribution).is_some_and(|d| d == digest)
    })
}

/// Whether `attribution` shows that the holder of the key of `card` sent
/// this introduction, `card` and `request`, to the mailbox `mailbox`, under
/// `shared`, the key the introduction itself opened under.
pub fn verifies_introduction(
    hrp: &str,
    mailbox: MailboxId,
    key: &PrivateKey,
    shared: &[u8; 32],
    card: &PaymentRequest,
    request: Option<&PaymentRequest>,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &mailbox);
    introduction_digest(card, request).is_some_and(|digest| {
        open(
            key,
            Some(&card.opening.key),
            Some(shared),
            &info,
            attribution,
        )
        .is_some_and(|d| d == digest)
    })
}

/// Verify the optional attribution against the exact handoff and mailbox.
/// The caller chooses `from`: a card key belonging to this mailbox's
/// contact, and the key the pair shares, without which nothing is
/// attributed to a contact.
pub fn verifies_attribution<P: AccountProver>(
    hrp: &str,
    mailbox: MailboxId,
    key: &PrivateKey,
    from: Peer,
    handoff: &CoinHandoff<P>,
    attribution: &[u8],
) -> bool {
    let info = envelope_info(hrp, Purpose::Attribution, &mailbox);
    verifies_handoff_attribution(&info, key, from, handoff, attribution)
}

fn verifies_handoff_attribution<P: AccountProver>(
    info: &Digest,
    key: &PrivateKey,
    from: Peer,
    handoff: &CoinHandoff<P>,
    attribution: &[u8],
) -> bool {
    from.shared.is_some()
        && open(key, Some(from.key), from.shared, info, attribution)
            .is_some_and(|digest| digest == handoff_digest(handoff))
}

/// Who a message is opened as sent by: the key of the sender's card and
/// the key shared with it, as [`Sender`] seals.
#[derive(Clone, Copy)]
pub struct Peer<'a> {
    pub key: &'a PublicKey,
    pub shared: Option<&'a [u8; 32]>,
}

/// The message `envelope` holds for the wallet whose mailbox key is `key`,
/// opened in anonymous mode when `sender` is `None`, else as authenticated
/// by that card key and shared key. `None` if it does not open so, or holds
/// no message.
pub fn open_message(
    hrp: &str,
    opening: &MailboxOpening,
    key: &PrivateKey,
    sender: Option<Peer>,
    envelope: &[u8],
) -> Option<CourierMessage> {
    open_message_for(hrp, opening, key, sender, envelope)
}

/// [`open_message`] for a message whose handoff `P` proved.
pub fn open_message_for<P: AccountProver>(
    hrp: &str,
    opening: &MailboxOpening,
    key: &PrivateKey,
    sender: Option<Peer>,
    envelope: &[u8],
) -> Option<CourierMessage<P>> {
    let info = envelope_info(hrp, Purpose::Message, &opening.mailbox());
    let (sender, shared) = match sender {
        Some(peer) => (Some(peer.key), peer.shared),
        None => (None, None),
    };
    CourierMessage::decode(&open(key, sender, shared, &info, envelope)?)
}

/// The introduction `envelope` holds for the wallet whose mailbox key is
/// `key`, once split from its ciphertext ([`split_keyed`]): sealed under
/// `shared`, the key that ciphertext gives
/// ([`glass_core::courier::introduction_key`]), by a sender no card of which
/// is known before it opens. `None` if it does not open so, or holds another
/// message.
pub fn open_introduction_for<P: AccountProver>(
    hrp: &str,
    opening: &MailboxOpening,
    key: &PrivateKey,
    shared: &[u8; 32],
    envelope: &[u8],
) -> Option<CourierMessage<P>> {
    let info = envelope_info(hrp, Purpose::Message, &opening.mailbox());
    CourierMessage::decode(&open(key, None, Some(shared), &info, envelope)?)
        .filter(|message| matches!(message, CourierMessage::Introduction { .. }))
}

const DIRECT_PREFIX: &str = "glass-handoff-v1:";
const SALT_BYTES: usize = 16;
const SELECTOR_BYTES: usize = 32;
const DIRECT_HEADER: usize = SALT_BYTES + SELECTOR_BYTES;
const MAX_CIPHERTEXT_BYTES: usize = 512 * 1024;
const MIN_CIPHERTEXT_BYTES: usize = ENC_BYTES + 16;

/// A recipient-sealed handoff for direct transfer as text. A fresh salt lets
/// the receiving wallet find its key without exposing a stable mailbox.
/// Someone who already knows a mailbox can test whether the selector is its.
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

    pub(crate) fn seal<P: AccountProver>(
        network: NetworkId,
        to: &MailboxOpening,
        sender: Option<&Sender>,
        handoff: CoinHandoff<P>,
    ) -> Option<Self> {
        if handoff.coin().recipient != to.address() {
            return None;
        }
        let mailbox = to.mailbox();
        let mut rng = rand::make_rng::<rand::rngs::StdRng>();
        let salt = rng.random();
        let selector = direct_hash("scsv/direct-selector/v1", network, mailbox, &salt);
        let info = direct_hash("scsv/direct-handoff/v1", network, mailbox, &salt);
        let message = match sender {
            Some(sender) => CourierMessage::AttributedHandoff {
                attribution: seal(
                    &to.key,
                    Some(&sender.key),
                    sender.shared.as_ref(),
                    &direct_hash("scsv/direct-attribution/v1", network, mailbox, &salt),
                    &handoff_digest(&handoff),
                    &mut rng,
                ),
                handoff,
            },
            None => CourierMessage::Handoff { handoff },
        };
        let plaintext = message.encode()?;
        if plaintext.len() > MAX_CIPHERTEXT_BYTES - MIN_CIPHERTEXT_BYTES {
            return None;
        }
        let ciphertext = seal(&to.key, None, None, &info, &plaintext, &mut rng);
        Some(Self {
            salt,
            selector,
            ciphertext,
        })
    }

    pub(crate) fn is_to(&self, network: NetworkId, mailbox: MailboxId) -> bool {
        direct_hash("scsv/direct-selector/v1", network, mailbox, &self.salt) == self.selector
    }

    pub(crate) fn open<P: AccountProver>(
        &self,
        network: NetworkId,
        to: &MailboxOpening,
        key: &PrivateKey,
    ) -> Option<(CoinHandoff<P>, Option<Vec<u8>>)> {
        let mailbox = to.mailbox();
        if !self.is_to(network, mailbox) {
            return None;
        }
        let info = direct_hash("scsv/direct-handoff/v1", network, mailbox, &self.salt);
        let (handoff, attribution) =
            match CourierMessage::decode(&open(key, None, None, &info, &self.ciphertext)?)? {
                CourierMessage::Handoff { handoff } => (handoff, None),
                CourierMessage::AttributedHandoff {
                    handoff,
                    attribution,
                } => (handoff, Some(attribution)),
                _ => return None,
            };
        (handoff.coin().recipient == to.address()).then_some((handoff, attribution))
    }

    pub(crate) fn verifies_attribution<P: AccountProver>(
        &self,
        network: NetworkId,
        mailbox: MailboxId,
        key: &PrivateKey,
        from: Peer,
        handoff: &CoinHandoff<P>,
        attribution: &[u8],
    ) -> bool {
        let info = direct_hash("scsv/direct-attribution/v1", network, mailbox, &self.salt);
        verifies_handoff_attribution(&info, key, from, handoff, attribution)
    }
}

fn direct_hash(
    tag: &str,
    network: NetworkId,
    mailbox: MailboxId,
    salt: &[u8; SALT_BYTES],
) -> Digest {
    let mut preimage = [0; 32 + 32 + SALT_BYTES];
    preimage[..32].copy_from_slice(&network.0);
    preimage[32..64].copy_from_slice(&mailbox.0);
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
    use glass_core::courier::ContactKemKey;
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;

    /// The ML-KEM key [`card`]`(n)` carries.
    fn kem(n: u8) -> ContactKemKey {
        ContactKemKey::from_seed(IDSeed([n; 32]).contact_kem_seed(0))
    }

    fn card(n: u8) -> (PaymentRequest, PrivateKey) {
        let key = IDSeed([n; 32]).mailbox_key(0);
        let opening = MailboxOpening {
            key: key.derive_pubkey(),
            binding: [n; 32],
        };
        let request = PaymentRequest {
            card: true,
            kem: Some(kem(n).public()),
            ..PaymentRequest::new(
                Chain::Local,
                glass_core::parameters::NetworkId::unbound(),
                opening,
                [n; 16],
            )
        }
        .signed(&key)
        .unwrap();
        (request, key)
    }

    fn handoff() -> CoinHandoff {
        let payment = glass_core::testing::payment(&[(card(1).0.opening.address(), Value(3))]);
        CoinHandoff::Coin(Box::new(payment.coin(0)))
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
                mailbox: card.mailbox(),
                time: 1_700_000_000,
            },
            CourierMessage::AttributedHandoff {
                handoff: handoff(),
                attribution: vec![1, 2, 3],
            },
            CourierMessage::Decline {
                request_hash: [8; 32],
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
            assert_eq!(CourierMessage::<Mock>::decode(&truncated), None);
            assert_eq!(
                CourierMessage::<Mock>::decode(&[bytes, vec![0]].concat()),
                None
            );
        }
        // An unsigned card is not sent, and a card whose text is changed is
        // not read.
        let unsigned = PaymentRequest::new(Chain::Local, card.network, card.opening, [1; 16]);
        assert_eq!(
            CourierMessage::<Mock>::Request { request: unsigned }.encode(),
            None
        );
        let mut forged = wire::encode(&Wire::<Mock>::Request {
            request: card.encode().unwrap(),
        });
        let last = forged.len() - 1;
        forged[last] = if forged[last] == b'q' { b'p' } else { b'q' };
        assert_eq!(CourierMessage::<Mock>::decode(&forged), None);
        assert_eq!(CourierMessage::<Mock>::decode(b"garbage"), None);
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
                MailboxId([2; 32]),
                &[3; 16],
            )),
            "8a77682e4c7501166d093d8fbdc234a8225991618c286cce5b2d313650dcaa87"
        );
        let (to, key) = card(1);
        let (_, sender) = card(2);
        let (other, other_key) = card(3);
        let shared = [7; 32];
        let sender = Sender {
            key: sender,
            shared: Some(shared),
        };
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
        assert!(
            parsed
                .open::<Mock>(network, &to.opening, &other_key)
                .is_none()
        );
        assert!(
            parsed
                .open::<Mock>(another_network, &to.opening, &key)
                .is_none()
        );
        assert!(
            parsed
                .open::<Mock>(network, &other.opening, &other_key)
                .is_none()
        );

        let (opened, attribution) = parsed.open::<Mock>(network, &to.opening, &key).unwrap();
        assert_eq!(opened, handoff);
        let attribution = attribution.unwrap();
        let verifies = |sealed: &DetachedHandoff, shared: &[u8; 32]| {
            let from = Peer {
                key: &sender.key.derive_pubkey(),
                shared: Some(shared),
            };
            sealed.verifies_attribution(
                network,
                to.opening.mailbox(),
                &key,
                from,
                &handoff,
                &attribution,
            )
        };
        assert!(verifies(&parsed, &shared));
        assert!(!verifies(&parsed, &[8; 32]));
        assert!(!verifies(&again, &shared));

        let mut corrupted = parsed.clone();
        *corrupted.ciphertext.last_mut().unwrap() ^= 1;
        assert!(corrupted.open::<Mock>(network, &to.opening, &key).is_none());
        corrupted = parsed;
        corrupted.selector = direct_hash(
            "scsv/direct-selector/v1",
            another_network,
            to.opening.mailbox(),
            &corrupted.salt,
        );
        assert!(
            corrupted
                .open::<Mock>(another_network, &to.opening, &key)
                .is_none()
        );
    }

    #[test]
    fn attribution_binds_the_handoff_mailbox_and_contact_keys() {
        let (recipient, key) = card(1);
        let (_, sender) = card(2);
        let (other, other_key) = card(3);
        let hrp = Chain::Local.hrp();
        let shared = [7; 32];
        let sender = Sender {
            key: sender,
            shared: Some(shared),
        };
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

        let verifies = |address, sender: &PublicKey, shared: &[u8; 32], handoff: &CoinHandoff| {
            let from = Peer {
                key: sender,
                shared: Some(shared),
            };
            verifies_attribution(hrp, address, &key, from, handoff, &attribution)
        };
        let sender = sender.key.derive_pubkey();
        assert!(verifies(recipient.mailbox(), &sender, &shared, &handoff));
        assert!(!verifies(other.mailbox(), &sender, &shared, &handoff));
        assert!(!verifies(
            recipient.mailbox(),
            &other_key.derive_pubkey(),
            &shared,
            &handoff
        ));
        // The card key alone, without the key the pair shares, attributes
        // nothing.
        assert!(!verifies(recipient.mailbox(), &sender, &[8; 32], &handoff));
        let CoinHandoff::Coin(mut altered) = handoff else {
            unreachable!();
        };
        altered.coin.amount = Value(4);
        assert!(!verifies(
            recipient.mailbox(),
            &sender,
            &shared,
            &CoinHandoff::Coin(altered)
        ));
    }

    /// A message opens only for its recipient, in the mode it was sealed
    /// in, under the key it was sealed under; one sealed behind a
    /// ciphertext opens once that is split off.
    #[test]
    fn an_envelope_opens_for_its_recipient_in_its_mode_only() {
        let (to, key) = card(1);
        let (_, other) = card(2);
        let message = CourierMessage::<Mock>::Cancel {
            request_hash: [9; 32],
        };
        let hrp = Chain::Local.hrp();
        let anonymous = seal_message(hrp, &to.opening, None, &message).unwrap();
        let from = other.derive_pubkey();
        let open = |key: &PrivateKey, sender: Option<Peer>, envelope: &[u8]| {
            open_message(hrp, &to.opening, key, sender, envelope)
        };
        let peer = |shared| Some(Peer { key: &from, shared });
        assert_eq!(open(&key, None, &anonymous), Some(message.clone()));
        assert_eq!(open(&other, None, &anonymous), None);
        assert_eq!(open(&key, peer(None), &anonymous), None);
        let shared = [7; 32];
        let sender = Sender {
            key: other,
            shared: Some(shared),
        };
        let authenticated = seal_message(hrp, &to.opening, Some(&sender), &message).unwrap();
        assert_eq!(open(&key, None, &authenticated), None);
        assert_eq!(open(&key, peer(None), &authenticated), None);
        assert_eq!(open(&key, peer(Some(&[8; 32])), &authenticated), None);
        assert_eq!(
            open(&key, peer(Some(&shared)), &authenticated),
            Some(message.clone())
        );

        let ct = [5; KEM_CT_BYTES];
        let behind = keyed(&ct, &authenticated);
        assert_eq!(open(&key, peer(Some(&shared)), &behind), None);
        let (split, envelope) = split_keyed(&behind).unwrap();
        assert_eq!(split, ct);
        assert_eq!(open(&key, peer(Some(&shared)), envelope), Some(message));
        assert_eq!(split_keyed(&ct[1..]), None);
    }

    /// An introduction opens under the key it was sealed under alone, and
    /// its attribution verifies under that key and its card's; another
    /// message sealed so is no introduction.
    #[test]
    fn an_introduction_opens_under_its_key_alone() {
        let (to, key) = card(1);
        let (mine, my_key) = card(2);
        let hrp = Chain::Local.hrp();
        let shared = [7; 32];
        let sender = Sender {
            key: my_key,
            shared: Some(shared),
        };
        let introduction = CourierMessage::<Mock>::Introduction {
            card: mine.clone(),
            request: None,
            attribution: Vec::new(),
        };
        let envelope = seal_message(hrp, &to.opening, Some(&sender), &introduction).unwrap();
        let open = |shared: &[u8; 32], envelope: &[u8]| {
            open_introduction_for::<Mock>(hrp, &to.opening, &key, shared, envelope)
        };
        assert_eq!(open_message(hrp, &to.opening, &key, None, &envelope), None);
        assert_eq!(open(&[8; 32], &envelope), None);
        let Some(CourierMessage::Introduction {
            card,
            request,
            attribution,
        }) = open(&shared, &envelope)
        else {
            panic!("an introduction");
        };
        assert_eq!(card, mine);
        let verifies = |shared: &[u8; 32], card: &PaymentRequest| {
            verifies_introduction(
                hrp,
                to.mailbox(),
                &key,
                shared,
                card,
                request.as_deref(),
                &attribution,
            )
        };
        assert!(verifies(&shared, &card));
        assert!(!verifies(&[8; 32], &card));
        assert!(!verifies(&shared, &to));

        let cancel = CourierMessage::<Mock>::Cancel {
            request_hash: [9; 32],
        };
        let sealed = seal(
            &to.opening.key,
            None,
            Some(&shared),
            &envelope_info(hrp, Purpose::Message, &to.mailbox()),
            &cancel.encode().unwrap(),
            &mut rand::make_rng::<rand::rngs::StdRng>(),
        );
        assert_eq!(open(&shared, &sealed), None);
    }
}
