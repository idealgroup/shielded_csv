//! Contacts: the people a wallet exchanges cards with (spec: Contact cards,
//! Courier messages). A contact's cards for this wallet name where to reach
//! it, and the wallet's cards for the contact are addresses it issued and
//! keeps for that contact alone; the card keys on both sides authenticate
//! their messages. Everything here is persisted in the keyfile and its
//! backup.

use glass_core::hash::Digest;
use glass_core::resource::id::{MailboxId, MailboxOpening, PublicKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

use crate::request::PaymentRequest;

/// A contact's stable identifier within one wallet.
pub type ContactId = u32;

/// How many earlier cards of a contact are kept, the newest, so that a
/// contact moving its card over and over cannot grow the list, or the keys a
/// mailbox is tried under, without end.
const EARLIER_CARDS_KEPT: usize = 16;

/// How many request hashes are kept as tombstones, the newest.
const TOMBSTONES_KEPT: usize = 1000;

/// How many request hashes a contact has cancelled are kept, the newest, so
/// that one contact's cancellations cannot push out any other tombstone.
const CANCELLED_KEPT: usize = 64;

/// A card: a signed request, persisted as its bech32m text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card(pub PaymentRequest);

impl Serialize for Card {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.encode().map_err(ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for Card {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        PaymentRequest::decode(&text)
            .map(Card)
            .map_err(de::Error::custom)
    }
}

/// A request this wallet sent a contact, on an address that counts as one of
/// its cards for that contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRequest {
    /// The blind index of the address the request asks to be paid at.
    pub index: u32,
    pub request: Card,
}

/// An outgoing rotation, retained until the new mailbox receives its acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingRotation {
    pub previous: u32,
    pub recipient: MailboxOpening,
    pub time: u64,
    pub envelope: Vec<u8>,
    /// Return routes a peer might use until this rotation is acknowledged.
    pub couriers: Vec<String>,
}

impl PendingRotation {
    pub fn keep_courier(&mut self, courier: &str) {
        if !self.couriers.iter().any(|known| known == courier) {
            self.couriers.push(courier.to_owned());
        }
    }
}

/// An applied incoming rotation that may need another acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AppliedRotation {
    pub previous: PublicKey,
    pub card: Card,
    pub time: u64,
}

impl AppliedRotation {
    pub(crate) fn matches(&self, card: &PaymentRequest, time: u64) -> bool {
        self.time == time && self.card.0 == *card
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: ContactId,
    pub name: String,
    /// The contact's current card for this wallet: where its messages go.
    pub card: Card,
    /// Its earlier cards, newest first, whose keys still open its older
    /// messages.
    pub earlier: Vec<Card>,
    /// Whether `card` is the public card this wallet introduced itself to,
    /// until the contact accepts: its mailbox takes introductions only.
    pub pending: bool,
    /// The blind indices of this wallet's cards for the contact, oldest
    /// first: the last is current locally and may still be awaiting acknowledgement.
    pub mine: Vec<u32>,
    /// The courier this wallet's cards for the contact name, where it
    /// differs from the wallet's own.
    pub courier: Option<String>,
    /// The courier named by the card this wallet last sent the contact (the
    /// introduction's card, the acceptance's, or an update's), where it may
    /// have posted since: collected at even after the courier changed.
    pub told: Option<String>,
    /// The requests sent to the contact.
    pub requests: Vec<SentRequest>,
    /// When the last contact update applied was sent, in seconds.
    pub applied_at: u64,
    /// When the last update sent to the contact was sent, in seconds.
    pub sent_at: u64,
    /// Whether the contact is owed an update: after a restore from backup,
    /// which may predate the last one, after the courier its cards name
    /// changed, and when it accepts an introduction. Cleared by the send.
    pub due: bool,
    /// Hashes of the requests the contact cancelled, oldest first.
    cancelled: Vec<Digest>,
    pub(crate) pending_rotation: Option<PendingRotation>,
    pub(crate) applied_rotation: Option<AppliedRotation>,
    /// The mailbox of the first card this wallet held for the contact. It
    /// never changes, so it tells this peer from another that a diverged
    /// copy of the wallet gave the same id and card index.
    pub(crate) origin: MailboxId,
}

impl Contact {
    /// The blind index of this wallet's current card for the contact.
    pub fn my_card(&self) -> u32 {
        *self.mine.last().expect("a contact has a card of ours")
    }

    /// The last card this wallet knows the peer has learned.
    pub(crate) fn acknowledged_card(&self) -> u32 {
        self.pending_rotation
            .as_ref()
            .map_or_else(|| self.my_card(), |rotation| rotation.previous)
    }

    /// The contact's cards, current first.
    pub fn cards(&self) -> impl Iterator<Item = &PaymentRequest> {
        std::iter::once(&self.card.0).chain(self.earlier.iter().map(|card| &card.0))
    }

    fn holds(&self, mailbox: MailboxId) -> bool {
        self.cards().any(|card| card.mailbox() == mailbox)
    }

    fn keeps_mailbox(&self, index: u32) -> bool {
        self.mine.contains(&index) || self.requests.iter().any(|sent| sent.index == index)
    }
}

/// What kind of mailbox an address of this wallet is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The current public card.
    Public,
    /// A card, or the address of a request, kept for this contact.
    Contact(ContactId),
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contacts {
    /// The blind index of the public card.
    public: Option<u32>,
    contacts: Vec<Contact>,
    next_id: ContactId,
    /// Hashes of requests this wallet paid or dismissed, oldest first, to
    /// ignore whoever sends them. Requests a contact cancelled are kept with
    /// that contact.
    tombstones: Vec<Digest>,
    /// The courier this wallet's cards name for contacts with no courier of
    /// their own; with none, the wallet's courier at the time.
    courier: Option<String>,
}

impl Contacts {
    pub fn public_card(&self) -> Option<u32> {
        self.public
    }

    pub(crate) fn set_public_card(&mut self, index: u32) {
        self.public = Some(index);
    }

    pub fn list(&self) -> &[Contact] {
        &self.contacts
    }

    pub fn get(&self, id: ContactId) -> Option<&Contact> {
        self.contacts.iter().find(|c| c.id == id)
    }

    /// A newer backup must keep the card assignments and rotation progress
    /// that this copy may already have exposed to its contacts, each for the
    /// same peer ([`Contact::origin`]).
    pub(crate) fn preserves_rotations(&self, saved: &Self) -> bool {
        saved.contacts.iter().all(|contact| {
            let Some(later) = self.get(contact.id) else {
                return false;
            };
            if later.origin != contact.origin || !later.mine.starts_with(&contact.mine) {
                return false;
            }
            if later.mine.len() == contact.mine.len()
                && let Some(new) = &later.pending_rotation
            {
                let Some(old) = &contact.pending_rotation else {
                    return false;
                };
                if old.previous != new.previous
                    || old.recipient != new.recipient
                    || old.time != new.time
                    || old.envelope != new.envelope
                    || !old
                        .couriers
                        .iter()
                        .all(|courier| new.couriers.contains(courier))
                {
                    return false;
                }
            }
            contact.applied_rotation.as_ref().is_none_or(|old| {
                later
                    .applied_rotation
                    .as_ref()
                    .is_some_and(|new| new == old || new.time > old.time)
            })
        })
    }

    /// A saved pending rotation must replace this contact's previous card
    /// with its latest issued one.
    pub(crate) fn valid_rotations(&self, addresses_issued: u32) -> bool {
        self.contacts.iter().all(|contact| {
            let Some(rotation) = &contact.pending_rotation else {
                return true;
            };
            let [.., previous, current] = &contact.mine[..] else {
                return false;
            };
            !contact.pending
                && rotation.previous == *previous
                && previous < current
                && *current < addresses_issued
                && rotation.time <= contact.sent_at
                && !rotation.couriers.is_empty()
        })
    }

    pub(crate) fn get_mut(&mut self, id: ContactId) -> Option<&mut Contact> {
        self.contacts.iter_mut().find(|c| c.id == id)
    }

    /// The contact one of whose cards, current or earlier, has the mailbox
    /// `mailbox`.
    pub fn holding(&self, mailbox: MailboxId) -> Option<&Contact> {
        self.contacts.iter().find(|c| c.holds(mailbox))
    }

    /// What the mailbox of the address at blind index `index` is kept for.
    pub fn role(&self, index: u32) -> Role {
        if self.public == Some(index) {
            return Role::Public;
        }
        self.contacts
            .iter()
            .find(|c| c.keeps_mailbox(index))
            .map_or(Role::Other, |c| Role::Contact(c.id))
    }

    /// Whether the address at `index` is a card kept for a contact, not just
    /// the address of a request sent to one.
    pub fn is_card(&self, index: u32) -> bool {
        self.contacts.iter().any(|c| c.mine.contains(&index))
    }

    /// A new contact whose current card is `card`, given the card of this
    /// wallet's at `mine` for it.
    pub(crate) fn add(
        &mut self,
        name: String,
        card: PaymentRequest,
        mine: u32,
        pending: bool,
        sent_at: u64,
        told: Option<String>,
    ) -> ContactId {
        let id = self.next_id;
        self.next_id += 1;
        self.contacts.push(Contact {
            id,
            name,
            origin: card.mailbox(),
            card: Card(card),
            earlier: Vec::new(),
            pending,
            mine: vec![mine],
            courier: None,
            told,
            requests: Vec::new(),
            applied_at: 0,
            sent_at,
            due: false,
            cancelled: Vec::new(),
            pending_rotation: None,
            applied_rotation: None,
        });
        id
    }

    /// Apply a contact update from contact `id`, sent at `time`, carrying its
    /// new card: only if `time` is later than the last applied. A card at
    /// the address of the current one only changes its courier; another
    /// becomes current and the one it replaces is kept as an earlier card.
    /// Whether it applied.
    pub(crate) fn apply_update(&mut self, id: ContactId, card: PaymentRequest, time: u64) -> bool {
        let Some(contact) = self.get_mut(id) else {
            return false;
        };
        if time <= contact.applied_at {
            return false;
        }
        contact.applied_at = time;
        // It accepted: it learns the courier this wallet's cards name now,
        // which may have changed while it was pending.
        contact.due |= contact.pending;
        contact.pending = false;
        if card.mailbox() != contact.card.0.mailbox() {
            let old = std::mem::replace(&mut contact.card, Card(card));
            let (new, old_mailbox) = (contact.card.0.mailbox(), old.0.mailbox());
            contact
                .earlier
                .retain(|c| c.0.mailbox() != new && c.0.mailbox() != old_mailbox);
            contact.earlier.insert(0, old);
            contact.earlier.truncate(EARLIER_CARDS_KEPT);
        } else {
            contact.card = Card(card);
        }
        true
    }

    /// The time an update to contact `id` is sent at: `now`, or one second
    /// after the last update sent to it if the clock has not advanced.
    pub(crate) fn update_time(&self, id: ContactId, now: u64) -> u64 {
        now.max(self.get(id).map_or(0, |c| c.sent_at + 1))
    }

    /// Whether a request with hash `request_hash` from contact `from` is to
    /// be ignored: paid or dismissed, or cancelled by that contact.
    pub fn is_tombstoned(&self, request_hash: &Digest, from: ContactId) -> bool {
        self.tombstones.contains(request_hash)
            || self
                .get(from)
                .is_some_and(|c| c.cancelled.contains(request_hash))
    }

    /// The request hashes tombstoned as paid or dismissed, oldest first.
    pub(crate) fn paid_tombstones(&self) -> &[Digest] {
        &self.tombstones
    }

    /// Put back the paid and dismissed tombstones as they were (`before`,
    /// from [`Self::paid_tombstones`]): the payment that changed them was
    /// unmade. The list is restored whole, in its order, so that which
    /// request is forgotten next is as before the payment too.
    pub(crate) fn restore_tombstones(&mut self, before: Vec<Digest>) {
        self.tombstones = before;
    }

    /// Ignore requests with hash `request_hash`: from contact `by` only if
    /// given (it cancelled them), else from anyone (paid or dismissed).
    pub(crate) fn tombstone(&mut self, by: Option<ContactId>, request_hash: Digest) {
        let (list, kept) = match by {
            None => (&mut self.tombstones, TOMBSTONES_KEPT),
            Some(id) => match self.contacts.iter_mut().find(|c| c.id == id) {
                Some(contact) => (&mut contact.cancelled, CANCELLED_KEPT),
                None => return,
            },
        };
        if !list.contains(&request_hash) {
            list.push(request_hash);
            if list.len() > kept {
                list.remove(0);
            }
        }
    }

    /// The courier cards name for contacts with no courier of their own.
    pub fn courier(&self) -> Option<&String> {
        self.courier.as_ref()
    }

    /// Name `courier` in every card: the default, and no contact's own.
    pub(crate) fn set_courier(&mut self, courier: Option<String>) {
        self.courier = courier;
        for contact in &mut self.contacts {
            contact.courier = None;
        }
    }

    /// The contacts that have accepted and are owed an update.
    pub fn due(&self) -> Vec<ContactId> {
        self.contacts
            .iter()
            .filter(|c| c.due && !c.pending)
            .map(|c| c.id)
            .collect()
    }

    pub(crate) fn set_due(&mut self, id: ContactId, due: bool) {
        if let Some(contact) = self.get_mut(id) {
            contact.due = due;
        }
    }

    pub(crate) fn set_all_due(&mut self) {
        for contact in &mut self.contacts {
            contact.due = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Chain;
    use glass_core::parameters::NetworkId;
    use glass_core::resource::id::{IDSeed, MailboxOpening};

    fn card(n: u8) -> PaymentRequest {
        let key = IDSeed([n; 32]).mailbox_key(0);
        let opening = MailboxOpening {
            key: key.derive_pubkey(),
            binding: [n; 32],
        };
        PaymentRequest::new(Chain::Local, NetworkId::unbound(), opening, [n; 16])
            .signed(&key)
            .unwrap()
    }

    #[test]
    fn updates_apply_once_in_time_order_and_keep_earlier_cards() {
        let mut contacts = Contacts::default();
        let id = contacts.add("bob".into(), card(1), 3, true, 0, None);
        assert_eq!(contacts.role(3), Role::Contact(id));
        assert_eq!(contacts.role(4), Role::Other);
        assert!(contacts.apply_update(id, card(2), 10));
        let bob = contacts.get(id).unwrap();
        assert!(!bob.pending);
        assert_eq!(bob.card.0, card(2));
        assert_eq!(bob.earlier, vec![Card(card(1))]);
        // A replay and an older update do nothing.
        assert!(!contacts.apply_update(id, card(2), 10));
        assert!(!contacts.apply_update(id, card(1), 9));
        assert_eq!(contacts.get(id).unwrap().card.0, card(2));
        // The same address again only replaces the card, keeping the rest.
        let mut again = card(2);
        again.courier = Some("http://courier.test".into());
        assert!(contacts.apply_update(id, again.clone(), 11));
        let bob = contacts.get(id).unwrap();
        assert_eq!(bob.card.0, again);
        assert_eq!(bob.earlier, vec![Card(card(1))]);
        // Going back to an earlier card moves it out of the earlier list.
        assert!(contacts.apply_update(id, card(1), 12));
        let bob = contacts.get(id).unwrap();
        assert_eq!(bob.card.0, card(1));
        assert_eq!(bob.earlier, vec![Card(again)]);
    }

    /// Two copies of one wallet can each give a different peer the same
    /// contact id and card index: neither is a later state of the other.
    #[test]
    fn a_fork_that_gives_the_card_to_another_peer_preserves_nothing() {
        let mut saved = Contacts::default();
        saved.add("bob".into(), card(1), 3, false, 0, None);
        let mut fork = Contacts::default();
        fork.add("eve".into(), card(5), 3, false, 0, None);
        assert!(!fork.preserves_rotations(&saved));
        assert!(!saved.preserves_rotations(&fork));

        // The same peer still does, whatever its card has become since.
        let mut later = saved.clone();
        assert!(later.apply_update(0, card(2), 10));
        later.get_mut(0).unwrap().name = "robert".into();
        assert!(later.preserves_rotations(&saved));
    }

    #[test]
    fn update_times_are_strictly_increasing() {
        let mut contacts = Contacts::default();
        let id = contacts.add("bob".into(), card(1), 3, false, 100, None);
        assert_eq!(contacts.update_time(id, 50), 101);
        assert_eq!(contacts.update_time(id, 500), 500);
    }

    /// Accepting an introduction makes the contact due an update, and the
    /// update is cleared only for the contact it was sent to.
    #[test]
    fn accepting_an_introduction_makes_the_contact_due() {
        let mut contacts = Contacts::default();
        let pending = contacts.add("bob".into(), card(1), 3, true, 0, None);
        let other = contacts.add("eve".into(), card(5), 4, false, 0, None);
        assert!(contacts.due().is_empty());
        assert!(contacts.apply_update(pending, card(2), 10));
        assert_eq!(contacts.due(), vec![pending]);
        contacts.set_all_due();
        assert_eq!(contacts.due(), vec![pending, other]);
        contacts.set_due(pending, false);
        assert_eq!(contacts.due(), vec![other]);
    }

    /// One contact's cancellations cannot push out another's, or the paid
    /// and dismissed hashes.
    #[test]
    fn cancellations_do_not_evict_other_tombstones() {
        let mut contacts = Contacts::default();
        let id = contacts.add("bob".into(), card(1), 3, false, 0, None);
        contacts.tombstone(None, [9; 32]);
        for n in 0..=CANCELLED_KEPT as u32 * 2 {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            contacts.tombstone(Some(id), hash);
        }
        assert!(contacts.is_tombstoned(&[9; 32], id));
        assert!(!contacts.is_tombstoned(&[0; 32], id));
        let mut newest = [0; 32];
        newest[..4].copy_from_slice(&(CANCELLED_KEPT as u32 * 2).to_be_bytes());
        assert!(contacts.is_tombstoned(&newest, id));
    }

    #[test]
    fn tombstones_keep_the_newest() {
        let mut contacts = Contacts::default();
        for n in 0..=TOMBSTONES_KEPT as u32 {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            contacts.tombstone(None, hash);
        }
        assert!(!contacts.is_tombstoned(&[0; 32], 0));
        assert!(contacts.is_tombstoned(
            &{
                let mut hash = [0; 32];
                hash[..4].copy_from_slice(&1u32.to_be_bytes());
                hash
            },
            0
        ));
    }

    /// Unmaking a batch whose tombstones pushed out the oldest ones, one of
    /// them paid again in the batch, puts the list back in its order: the
    /// request forgotten next is the one that would have been.
    #[test]
    fn restoring_tombstones_keeps_their_order() {
        let hash = |n: u32| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            hash
        };
        let mut contacts = Contacts::default();
        for n in 0..TOMBSTONES_KEPT as u32 {
            contacts.tombstone(None, hash(n));
        }
        let before = contacts.paid_tombstones().to_vec();
        // A new request pushes out 0; paying 0 again pushes out 1.
        contacts.tombstone(None, hash(u32::MAX));
        contacts.tombstone(None, hash(0));
        assert!(!contacts.is_tombstoned(&hash(1), 0));
        contacts.restore_tombstones(before.clone());
        assert_eq!(contacts.paid_tombstones(), &before[..]);
        // The next new request pushes out 0, as it would have, not 1.
        contacts.tombstone(None, hash(u32::MAX - 1));
        assert!(!contacts.is_tombstoned(&hash(0), 0));
        assert!(contacts.is_tombstoned(&hash(1), 0));
    }

    /// A contact's cancellation covers only its own requests; a payment or
    /// dismissal covers the request whoever sends it.
    #[test]
    fn a_cancellation_binds_only_its_sender() {
        let mut contacts = Contacts::default();
        contacts.add("a".into(), card(1), 3, false, 0, None);
        contacts.add("b".into(), card(2), 4, false, 0, None);
        contacts.tombstone(Some(0), [1; 32]);
        assert!(contacts.is_tombstoned(&[1; 32], 0));
        assert!(!contacts.is_tombstoned(&[1; 32], 1));
        contacts.tombstone(None, [2; 32]);
        assert!(contacts.is_tombstoned(&[2; 32], 0) && contacts.is_tombstoned(&[2; 32], 1));
    }
}
