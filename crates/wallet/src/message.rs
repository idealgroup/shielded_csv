//! Courier messages: what wallets send each other through couriers, sealed
//! in an HPKE envelope to the key of the recipient's address (spec: Courier
//! messages). The courier sees only the envelope.
//!
//! The plaintext is one [`CourierMessage`] in the wire encoding
//! ([`glass_core::wire`]): a variant tag, then its fields. A card or request
//! is carried as its bech32m text, which holds its own signature.

use glass_core::courier::{Purpose, envelope_info, open, seal};
use glass_core::hash::{Digest, hash_bytes};
use glass_core::relations::coin::CoinHandoff;
use glass_core::resource::id::{Address, AddressOpening, PrivateKey, PublicKey};
use glass_core::wire;
use serde::{Deserialize, Serialize};

use crate::request::PaymentRequest;

/// What a wallet sends another through a courier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CourierMessage {
    /// To a public card: the sender's card for the recipient.
    Introduction { card: PaymentRequest },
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
}

/// [`CourierMessage`] as it is encoded: cards and requests as their text.
#[derive(Serialize, Deserialize)]
enum Wire {
    Introduction {
        card: String,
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
}

impl CourierMessage {
    /// The message's wire encoding. `None` if a card or request it carries
    /// cannot be encoded (it is unsigned or too long).
    pub fn encode(&self) -> Option<Vec<u8>> {
        let text = |request: &PaymentRequest| request.encode().ok();
        Some(wire::encode(&match self {
            Self::Introduction { card } => Wire::Introduction { card: text(card)? },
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
        }))
    }

    /// Read a message; `None` unless `bytes` are exactly one, with every
    /// card and request in it valid and signed.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let card = |text: &str| PaymentRequest::decode(text).ok();
        Some(match wire::decode_exact(bytes)? {
            Wire::Introduction { card: text } => Self::Introduction { card: card(&text)? },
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
        })
    }
}

/// Seal a message to its recipient. A handoff opens with just the receiving
/// key, including when it carries a separate authenticated attribution.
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
        let attribution = seal(
            &to.key,
            Some(sender),
            &envelope_info(hrp, Purpose::Attribution, &address),
            &hash_bytes(&wire::encode(handoff)),
            &mut rng,
        );
        let message = CourierMessage::AttributedHandoff {
            handoff: handoff.clone(),
            attribution,
        };
        return Some(seal(&to.key, None, &info, &message.encode()?, &mut rng));
    }
    Some(seal(&to.key, sender, &info, &message.encode()?, &mut rng))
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
    open(key, Some(sender), &info, attribution)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Chain;
    use glass_core::claim::coin::{Coin, CoinAccumulatorRoot};
    use glass_core::ledger::{StateRoot, accumulator::Accumulator, mmr::MmrAccumulator};
    use glass_core::relations::coin::{
        CoinOpening, CoinProof, CoinRelationProof, CoinStatement, CoinWitness,
    };
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;

    fn card(n: u8) -> (PaymentRequest, PrivateKey) {
        let key = IDSeed([n; 32]).address_key(0);
        let opening = AddressOpening {
            key: key.derive_pubkey(),
            binding: [n; 32],
        };
        let request = PaymentRequest::new(Chain::Local, opening, [n; 16])
            .signed(&key)
            .unwrap();
        (request, key)
    }

    fn handoff() -> CoinHandoff {
        let coin = Coin {
            tag: [1; 32],
            recipient: card(1).0.address(),
            amount: Value(3),
        };
        let mut mmr = MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        CoinHandoff::Proof(Box::new(CoinProof {
            statement: CoinStatement {
                coin: coin.sent(StateRoot([3; 32])),
                sent_root: CoinAccumulatorRoot(mmr.get_root()),
                sent_count: 1,
            },
            witness: CoinWitness::Account(CoinOpening {
                coin,
                index: 0,
                opening: mmr.inclusion_proof_as_of(0, 1).unwrap(),
            }),
            proof: CoinRelationProof,
        }))
    }

    #[test]
    fn every_message_round_trips_and_nothing_else_reads_as_one() {
        let (card, _) = card(1);
        let messages = [
            CourierMessage::Introduction { card: card.clone() },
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
        let unsigned = PaymentRequest::new(Chain::Local, card.opening, [1; 16]);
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
        altered.statement.coin.amount = Value(4);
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
