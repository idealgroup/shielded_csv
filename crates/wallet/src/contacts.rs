//! Contacts: the people a wallet exchanges cards with (spec: Contact cards,
//! Courier messages). A contact's cards for this wallet name where to reach
//! it, and the wallet's cards for the contact are addresses it issued and
//! keeps for that contact alone; the card keys on both sides authenticate
//! their messages. Everything here is persisted in the keyfile and its
//! backup.

use glass_core::hash::Digest;
use glass_core::resource::id::{Address, MailboxId, MailboxOpening, PublicKey};
use glass_core::resource::value::Value;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

use crate::request::PaymentRequest;

/// A contact's stable identifier within one wallet.
pub type ContactId = u32;

/// How many earlier cards of a contact are kept, the newest, so that a
/// contact moving its card over and over cannot grow the list, or the keys a
/// mailbox is tried under, without end.
const EARLIER_CARDS_KEPT: usize = 16;

/// How many settled requests listed to this wallet are kept whole, as its
/// history: the newest listed. An open request is never dropped, nor one
/// whose decline is still owed.
const SETTLED_KEPT: usize = 100;

/// How many tombstones of requests this wallet paid or dismissed are kept,
/// the newest: the hashes their dropped records leave, and those of requests
/// it paid that no contact sent it. 4096 hashes are 128 KiB of the 1 MiB a
/// backup may hold.
const TOMBSTONES_KEPT: usize = 4096;

/// How many tombstones of a contact's cancelled requests are kept for it,
/// the newest, so that one contact's cancellations cannot push out another's
/// or this wallet's own tombstones. As many again are kept of the declines
/// sent it whose records were dropped.
const CANCELLED_KEPT: usize = 64;

/// How a request ended. Requests start `Open`. A request this wallet sent
/// ends `Paid`, `Declined` by the payee or `Cancelled` by this wallet; one
/// listed to this wallet ends `Paid` by it, `Dismissed` by it or `Cancelled`
/// by the contact that sent it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestState {
    Open,
    Paid,
    Declined,
    Cancelled,
    Dismissed,
}

impl RequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Paid => "paid",
            Self::Declined => "declined",
            Self::Cancelled => "cancelled",
            Self::Dismissed => "dismissed",
        }
    }

    /// Move to `new` at `at`, recorded in `changed_at`: a payment settles
    /// the request whatever it was, any other outcome only an open one.
    /// Whether it moved.
    fn settle(&mut self, changed_at: &mut u64, new: Self, at: u64) -> bool {
        if *self == new || (new != Self::Paid && *self != Self::Open) {
            return false;
        }
        *self = new;
        *changed_at = at;
        true
    }
}

/// Where a courier message was found: the courier, the blind index of the
/// mailbox, the entry, and when the courier took it, in Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arrival {
    pub courier: String,
    pub index: u32,
    pub entry: Digest,
    pub posted_at: u64,
}

/// Who asked for what: a request, named by its request hash, and the contact
/// that asked. The hash names what is paid; the same signed request sent by
/// two contacts is two requests, each the asking contact's, and a payment of
/// it settles both. Shown as the hash in hex, a dash and the contact id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId {
    pub hash: Digest,
    pub from: ContactId,
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", hex::encode(self.hash), self.from)
    }
}

/// A request a contact sent this wallet: the one record of it, from when it
/// is listed until it is settled and, the newest [`SETTLED_KEPT`], after.
/// Kept in the keyfile and the backup, so what is listed, paid or declined
/// does not depend on the courier still holding its entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedRequest {
    /// The request hash, which names it in tombstones, cancellations and
    /// declines.
    pub hash: Digest,
    /// The contact that asked: whose card key authenticated it. It may
    /// have been removed since ([`Contacts::is_removed`]).
    pub from: ContactId,
    /// The signed request, which a payment answers.
    pub request: Card,
    /// The mailbox of the card it was authenticated under: the contact's
    /// card for a request sent to a contact mailbox, the introduction's for
    /// one carried in an introduction. The same request carried under that
    /// card again, wherever it is posted, is this one.
    pub card: MailboxId,
    /// Where its messages were found, oldest first. Their entries stay at
    /// the courier while it is open, and are deleted once it is settled and
    /// the settlement saved: each leaves the record only once its deletion
    /// succeeded, so one that failed is tried again by a later pull, and the
    /// record is not dropped before every one has.
    pub arrivals: Vec<Arrival>,
    /// When the courier took its first message, in Unix seconds.
    pub received_at: u64,
    pub state: RequestState,
    /// When `state` last changed, in Unix seconds.
    pub changed_at: u64,
    /// Whether the contact is owed a decline of it: dismissed here, and the
    /// decline not sent yet.
    pub decline_due: bool,
    /// Whether another contact sent a request to the same mailbox while a
    /// record to it was kept: who holds the mailbox cannot be told, so a
    /// payment to it tells nobody who paid. Kept with the record, and passed
    /// to each later record to that mailbox while one is kept, so dropping
    /// the other contact's record does not make one contact look like the
    /// only one that asked.
    pub contested: bool,
    /// Whether it was dismissed because its contact was removed: settled
    /// for that contact alone, so the same request another contact sent
    /// stays as it stands.
    pub dismissed_by_removal: bool,
}

impl ReceivedRequest {
    pub fn id(&self) -> RequestId {
        RequestId {
            hash: self.hash,
            from: self.from,
        }
    }

    /// The mailbox of the address the request pays: a payment answers it
    /// when its handoff went there.
    pub fn mailbox(&self) -> MailboxId {
        self.request.0.mailbox()
    }

    pub fn amount(&self) -> Option<Value> {
        self.request.0.amount
    }

    pub fn memo(&self) -> Option<&str> {
        self.request.0.memo.as_deref()
    }

    fn settles_for_everyone(&self) -> bool {
        match self.state {
            RequestState::Paid => true,
            RequestState::Dismissed => !self.dismissed_by_removal,
            _ => false,
        }
    }
}

/// A card: a signed request, persisted as its bech32m text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card(pub PaymentRequest);

impl Card {
    /// Whether its amount, if any, is at most
    /// [`MAX_MONEY`](glass_core::parameters::MAX_MONEY): only a keyfile or
    /// backup saved before request amounts were bounded holds one that is
    /// not ([`Contacts::drop_unpayable_requests`]).
    pub(crate) fn is_payable(&self) -> bool {
        self.0.amount.is_none_or(|amount| amount.in_range())
    }
}

impl Serialize for Card {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.encode().map_err(ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for Card {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        PaymentRequest::decode_saved(&text)
            .map(Card)
            .map_err(de::Error::custom)
    }
}

/// A request an introduction carried that this wallet paid, kept once the
/// introduction is dismissed as settled
/// ([`crate::service::WalletService::dismiss_settled_introduction`]), when
/// the courier entries that listed it are deleted: what a front end shows of
/// it after the request itself is gone. It records the introducer's card
/// mailbox, the signed request (whose hash, amount, memo and opening it
/// shows; the opening names the payments that paid it, each
/// [`crate::history::Transfer::recipient_opening`]), when the courier first
/// took it, and when it was paid: the time of the newest payment to it, or
/// of the dismissal without one. Kept in the keyfile and the backup, every
/// one: at most one per request this wallet paid, from whichever card first
/// carried it ([`Contacts::paid_recorded`]), so
/// they grow no faster than history. A later copy of the wallet keeps every
/// one to replace the backup ([`Contacts::preserves_requests`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidIntroduced {
    /// The mailbox of the introducer's card, which names the introduction.
    pub card: MailboxId,
    pub request: Card,
    /// When the courier took it first, in Unix seconds.
    pub posted_at: u64,
    /// When it was paid, in Unix seconds (`0` without a clock).
    pub paid_at: u64,
}

impl PaidIntroduced {
    /// The request hash; `None` for a request that has none, which is never
    /// recorded.
    pub fn hash(&self) -> Option<Digest> {
        self.request.0.request_hash().ok()
    }
}

/// A request this wallet sent a contact, on an address that counts as one of
/// its cards for that contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRequest {
    /// The blind index of the address the request asks to be paid at.
    pub index: u32,
    pub request: Card,
    /// When it was sent, in Unix seconds.
    pub created_at: u64,
    pub state: RequestState,
    /// When `state` last changed, in Unix seconds.
    pub changed_at: u64,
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

/// A key this wallet shares with a contact
/// ([`glass_core::courier::introduction_key`],
/// [`glass_core::courier::contact_key`]), or an ML-KEM secret one derives
/// from. Its `Debug` shows none of it.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SharedKey(pub [u8; 32]);

impl std::fmt::Debug for SharedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedKey(..)")
    }
}

/// This wallet's encapsulation to the ML-KEM key of the card it added a
/// contact from, made once as the contact is added and saved with it, while
/// the contact is pending: every introduction sent it goes behind `ct` under
/// `key` ([`glass_core::courier::introduction_key`]), and the key the two
/// come to share derives from `key`, so the contact's acceptance opens
/// whichever introduction it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Introduced {
    pub ct: Vec<u8>,
    pub key: SharedKey,
}

/// This wallet's acceptance of a contact's introduction, from accepting it
/// until the contact confirms it, saved with the contact: a `ContactUpdate`
/// sealed to the card the introduction carried, once for each mailbox of this
/// wallet's an introduction from that card was found in, authenticated under
/// that mailbox's card, since the introducer opens it only under the card of
/// this wallet's it holds, and under the key the two share if it does
/// ([`ReplyVariant::key`]). Each variant is posted, unchanged on every retry,
/// until a courier takes it, and not again unless a fresh introduction in its
/// mailbox asks for it (`WalletService::answer_introduction`). The contact
/// confirms the acceptance with any message authenticated under its card and
/// a variant's key to a card of this wallet's for it, which only one that
/// read the acceptance can send: taking one ends it, every variant with it
/// ([`Contacts::heard_from`]), whatever this wallet knows of the posts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingReply {
    pub recipient: MailboxOpening,
    pub variants: Vec<ReplyVariant>,
    /// This wallet's encapsulation to the ML-KEM key of the introducer's
    /// card, which every variant goes behind, and the secret it holds: a
    /// variant's key derives from them and the introduction it answers.
    pub ct: Vec<u8>,
    pub secret: SharedKey,
}

/// The acceptance as sealed under one card of this wallet's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplyVariant {
    /// The blind index of the mailbox an introduction was found in: the card
    /// of this wallet's whose key authenticates this variant.
    pub mailbox: u32,
    pub envelope: Vec<u8>,
    /// Where it is posted: the courier named by the card of the newest
    /// introduction answered, the one its sender named last, where it
    /// collects its card for this wallet while it waits.
    pub courier: String,
    /// The entries found in this mailbox that this variant answers, by
    /// courier and entry, each until this wallet deletes it
    /// ([`Contacts::forget_answered`]) or a listing of the mailbox at its
    /// courier no longer holds it ([`Contacts::keep_answered`]): one of them
    /// found again (by a later session, its deletion having failed) asks for
    /// nothing, and any other introduction in this mailbox asks for the
    /// variant again. Never by the time the courier lists an entry under,
    /// which depends on the entries it still holds: one posted after an
    /// earlier one was deleted can be listed no later than it.
    pub answers: Vec<(String, Digest)>,
    /// Whether a courier took this envelope: it is not posted again unless a
    /// fresh introduction asks for it.
    pub posted: bool,
    /// The key this variant is sealed under
    /// ([`glass_core::courier::contact_key`]), from the key the newest
    /// introduction in its mailbox was sealed under: the pair's key if the
    /// introducer holds this card.
    pub key: SharedKey,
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
    /// Tombstones of the requests the contact cancelled, oldest first: the
    /// hashes left of their dropped records, and of cancellations of
    /// requests not listed yet.
    cancelled: Vec<Digest>,
    /// The hashes of the requests from the contact that this wallet
    /// dismissed and sent the decline of, oldest first, left by their
    /// dropped records: what a later copy shows for a decline an earlier one
    /// owed.
    declined: Vec<Digest>,
    pub(crate) pending_rotation: Option<PendingRotation>,
    pub(crate) applied_rotation: Option<AppliedRotation>,
    /// This wallet's acceptance of the contact's introduction, until the
    /// contact confirms it.
    pub(crate) reply: Option<PendingReply>,
    /// The mailbox of the first card this wallet held for the contact. It
    /// never changes, so it tells this peer from another that a diverged
    /// copy of the wallet gave the same id and card index.
    pub(crate) origin: MailboxId,
    /// The key the two seal their messages to each other under, which
    /// takes the ML-KEM key of each side's card to derive: the acceptor has
    /// it from accepting the introduction, the introducer from the
    /// acceptance. Without it nothing authenticated is sent to the contact
    /// or taken from it.
    pub(crate) key: Option<SharedKey>,
    /// This wallet's encapsulation to the card the contact was added from,
    /// while it is pending.
    pub(crate) introduced: Option<Introduced>,
}

impl Contact {
    /// The blind index of this wallet's current card for the contact.
    pub fn my_card(&self) -> u32 {
        *self.mine.last().expect("a contact has a card of ours")
    }

    /// Whether this wallet's acceptance of the contact's introduction waits
    /// to be posted: a variant no courier is known to have taken, or one a
    /// fresh introduction asked for again.
    pub fn reply_pending(&self) -> bool {
        self.reply
            .as_ref()
            .is_some_and(|reply| reply.variants.iter().any(|v| !v.posted))
    }

    /// Whether the contact has not confirmed this wallet's acceptance of its
    /// introduction: no message authenticated under its card has reached a
    /// card of this wallet's for it since ([`Contacts::heard_from`]). Until
    /// one does, it may not hold this wallet's card for it.
    pub fn acceptance_unconfirmed(&self) -> bool {
        self.reply.is_some()
    }

    /// The key shared with the contact, once the two have agreed it: what
    /// every message between them is sealed under, beside a card's key.
    pub fn shared(&self) -> Option<&[u8; 32]> {
        self.key.as_ref().map(|key| &key.0)
    }

    /// While the contact is pending, this wallet's encapsulation to the
    /// ML-KEM key of its card, and the key that gives: what an introduction
    /// to it goes behind, and is sealed under.
    pub fn introduction(&self) -> Option<(&[u8], &[u8; 32])> {
        self.introduced
            .as_ref()
            .map(|introduced| (introduced.ct.as_slice(), &introduced.key.0))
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

    /// Where the contact might post to the mailbox at `index`: where it was
    /// last told to post, where its cards name now (its own courier, else
    /// `shared`), those a pending rotation named, and, for a request's
    /// address, the courier the request names, whatever came of it, since a
    /// payment to it may be in flight there. While the contact is pending,
    /// its acceptance can also come to this wallet's card for it at the
    /// courier of any request sent in the introduction. Each once, in that
    /// order.
    pub(crate) fn couriers<'a>(&'a self, shared: Option<&'a str>, index: u32) -> Vec<&'a str> {
        let mut couriers: Vec<&str> = Vec::new();
        couriers.extend(self.told.as_deref());
        let now = self.courier.as_deref().or(shared);
        couriers.extend(now.filter(|now| !couriers.contains(now)));
        if let Some(rotation) = &self.pending_rotation {
            for courier in &rotation.couriers {
                if !couriers.contains(&courier.as_str()) {
                    couriers.push(courier);
                }
            }
        }
        let card = self.pending && self.mine.contains(&index);
        for sent in self
            .requests
            .iter()
            .filter(|sent| card || sent.index == index)
        {
            if let Some(courier) = sent.request.0.courier.as_deref()
                && !couriers.contains(&courier)
            {
                couriers.push(courier);
            }
        }
        couriers
    }
}

/// A card this wallet gave a removed contact: its blind index, and the
/// couriers its mailbox is collected at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RemovedCard {
    index: u32,
    couriers: Vec<String>,
}

/// A request sent to a removed contact: the blind index of its address, its
/// hash, and the couriers that mailbox is collected at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RemovedRequest {
    index: u32,
    /// The request's hash ([`PaymentRequest::request_hash`]): which request
    /// of those another copy of the wallet may have sent at the same address
    /// this one is.
    hash: Option<Digest>,
    couriers: Vec<String>,
}

/// What is kept of a removed contact, for good: each mailbox it was given,
/// which it can pay at any time (its cards and the addresses of the requests
/// sent it, with which requests those were), and the couriers each is
/// collected at. Never dropped, so every address given out stays collected.
/// A mailbox's couriers are those it was collected at when the contact was
/// removed ([`Contact::couriers`]); they only grow after, by the routes a
/// backup this record replaces collected that same mailbox at
/// ([`Contacts::take_over_removed_routes`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Removed {
    id: ContactId,
    /// The contact's [`Contact::origin`].
    origin: MailboxId,
    /// This wallet's cards for it, in order.
    cards: Vec<RemovedCard>,
    /// The requests sent to it, in order.
    requests: Vec<RemovedRequest>,
}

impl Removed {
    fn new(contact: &Contact, shared: Option<&str>) -> Self {
        let couriers = |index| {
            let couriers = contact.couriers(shared, index);
            couriers.into_iter().map(str::to_owned).collect()
        };
        Self {
            id: contact.id,
            origin: contact.origin,
            cards: contact
                .mine
                .iter()
                .map(|&index| RemovedCard {
                    index,
                    couriers: couriers(index),
                })
                .collect(),
            requests: contact
                .requests
                .iter()
                .map(|sent| RemovedRequest {
                    index: sent.index,
                    hash: sent.request.0.request_hash().ok(),
                    couriers: couriers(sent.index),
                })
                .collect(),
        }
    }

    /// The indices of the mailboxes it keeps: its cards, then its requests.
    fn indices(&self) -> impl Iterator<Item = u32> + '_ {
        let cards = self.cards.iter().map(|card| card.index);
        cards.chain(self.requests.iter().map(|request| request.index))
    }

    /// The couriers the mailbox at `index` is collected at; `None` if it
    /// keeps no mailbox there.
    fn couriers_at(&self, index: u32) -> Option<&[String]> {
        let card = self.cards.iter().find(|card| card.index == index);
        let couriers = match card {
            Some(card) => &card.couriers,
            None => {
                let request = self.requests.iter().find(|r| r.index == index)?;
                &request.couriers
            }
        };
        Some(couriers)
    }

    /// Whether this record is a later state of `contact`: the same peer,
    /// its cards at the same addresses, and the same requests, by address
    /// and hash, in the same order. Routes are not compared. Update times
    /// order the updates one copy sends, but say nothing of what another
    /// copy sent: two copies can tell the contact different couriers in the
    /// same second, and a stale copy can send a later update of its own. So
    /// no record can tell from its own state that it knew every route the
    /// contact was told, and the routes of a live contact may rightly shrink
    /// too. The copy that removed the contact instead takes over the routes
    /// of the backup it replaces ([`Contacts::take_over_removed_routes`]).
    fn preserves(&self, contact: &Contact) -> bool {
        self.id == contact.id
            && self.origin == contact.origin
            && self.cards.len() >= contact.mine.len()
            && self
                .cards
                .iter()
                .zip(&contact.mine)
                .all(|(card, &index)| card.index == index)
            && self.requests.len() >= contact.requests.len()
            && self
                .requests
                .iter()
                .zip(&contact.requests)
                .all(|(kept, sent)| {
                    kept.index == sent.index && kept.hash == sent.request.0.request_hash().ok()
                })
    }

    /// Whether this is the record of the same removal as `other`, whatever
    /// couriers either collects its mailboxes at.
    fn same_removal(&self, other: &Self) -> bool {
        self.id == other.id
            && self.origin == other.origin
            && self
                .cards
                .iter()
                .map(|card| card.index)
                .eq(other.cards.iter().map(|card| card.index))
            && self
                .requests
                .iter()
                .map(|r| (r.index, r.hash))
                .eq(other.requests.iter().map(|r| (r.index, r.hash)))
    }
}

/// Add to `couriers` each of `routes` it does not hold yet, in order. True
/// if any was added.
fn add_routes<'a>(couriers: &mut Vec<String>, routes: impl IntoIterator<Item = &'a str>) -> bool {
    let mut added = false;
    for route in routes {
        if !couriers.iter().any(|kept| kept == route) {
            couriers.push(route.to_owned());
            added = true;
        }
    }
    added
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
    /// Tombstones of requests this wallet paid or dismissed, oldest first, to
    /// ignore whoever sends them again: the hashes left of their dropped
    /// records, and of requests no contact sent it. Requests a contact
    /// cancelled leave theirs with that contact.
    tombstones: Vec<Digest>,
    /// The courier this wallet's cards name for contacts with no courier of
    /// their own; with none, the wallet's courier at the time.
    courier: Option<String>,
    /// The requests contacts sent this wallet, one record each, oldest
    /// first: every open one, and the newest [`SETTLED_KEPT`] settled.
    received: Vec<ReceivedRequest>,
    /// Whether a payment to a payee that is no contact carries a card of this
    /// wallet's for the payee (off by default).
    share_card: bool,
    /// The cards given with payments: like the public card, they take
    /// introductions.
    shared: Vec<SharedCard>,
    /// The requests the user dismissed with an introduction, by the
    /// introducer's card mailbox and the request's hash, oldest first: that
    /// introducer's listing of it is closed, and it is not listed from that
    /// card again. The same request sent by anyone else (a contact that
    /// asked it first, whom the introducer forwarded it from) is not.
    dismissed_introduced: Vec<(MailboxId, Digest)>,
    /// The contacts removed, oldest first.
    removed: Vec<Removed>,
    /// The requests introductions carried that this wallet paid, recorded
    /// before their introduction or its entries were dropped, oldest first:
    /// every one ([`Self::record_paid_introduced`]).
    paid_introduced: Vec<PaidIntroduced>,
    /// The signed requests this wallet paid, by hash, each with the history
    /// id of the payment that paid it, oldest first: every one, as history
    /// keeps every payment, so it grows no faster than history. What tells a
    /// request this wallet paid from one it dismissed, whose tombstones are
    /// alike ([`Self::request_payments`]).
    paid_requests: Vec<(Digest, u64)>,
    /// The coins handed to this wallet in a handoff its payer's card key
    /// authenticated, by coin identifier, each with that contact: who told
    /// it who paid ([`Self::payer`]). Noted as the handoff is taken, so a
    /// coin kept pending and credited later is named too. At most one per
    /// coin received, so it grows no faster than history.
    payers: Vec<(Digest, ContactId)>,
}

/// A contact as keyfile formats up to 49 held it, before a contact pair
/// shared a key. Bincode encodes fields positionally, so the new fields must
/// be absent from the decoder.
#[derive(Deserialize)]
struct Contact49 {
    id: ContactId,
    name: String,
    card: Card,
    earlier: Vec<Card>,
    pending: bool,
    mine: Vec<u32>,
    courier: Option<String>,
    told: Option<String>,
    requests: Vec<SentRequest>,
    applied_at: u64,
    sent_at: u64,
    due: bool,
    cancelled: Vec<Digest>,
    declined: Vec<Digest>,
    pending_rotation: Option<PendingRotation>,
    applied_rotation: Option<AppliedRotation>,
    _reply: Option<PendingReply49>,
    origin: MailboxId,
}

#[derive(Deserialize)]
struct PendingReply49 {
    _recipient: MailboxOpening,
    _variants: Vec<ReplyVariant49>,
}

#[derive(Deserialize)]
struct ReplyVariant49 {
    _mailbox: u32,
    _envelope: Vec<u8>,
    _courier: String,
    _answers: Vec<(String, Digest)>,
    _posted: bool,
}

/// The contact with no shared key: nothing authenticated passes between the
/// two until they are introduced again. An acceptance it was owed, sealed as
/// its peer no longer opens it, is dropped.
impl From<Contact49> for Contact {
    fn from(saved: Contact49) -> Self {
        Self {
            id: saved.id,
            name: saved.name,
            card: saved.card,
            earlier: saved.earlier,
            pending: saved.pending,
            mine: saved.mine,
            courier: saved.courier,
            told: saved.told,
            requests: saved.requests,
            applied_at: saved.applied_at,
            sent_at: saved.sent_at,
            due: saved.due,
            cancelled: saved.cancelled,
            declined: saved.declined,
            pending_rotation: saved.pending_rotation,
            applied_rotation: saved.applied_rotation,
            reply: None,
            origin: saved.origin,
            key: None,
            introduced: None,
        }
    }
}

fn contacts49(saved: Vec<Contact49>) -> Vec<Contact> {
    saved.into_iter().map(Contact::from).collect()
}

/// Keyfile format 49, before a contact pair shared a key.
#[derive(Deserialize)]
pub(crate) struct Contacts49 {
    public: Option<u32>,
    contacts: Vec<Contact49>,
    next_id: ContactId,
    tombstones: Vec<Digest>,
    courier: Option<String>,
    received: Vec<ReceivedRequest>,
    share_card: bool,
    shared: Vec<SharedCard>,
    dismissed_introduced: Vec<(MailboxId, Digest)>,
    removed: Vec<Removed>,
    paid_introduced: Vec<PaidIntroduced>,
    paid_requests: Vec<(Digest, u64)>,
    payers: Vec<(Digest, ContactId)>,
}

impl From<Contacts49> for Contacts {
    fn from(saved: Contacts49) -> Self {
        Self {
            public: saved.public,
            contacts: contacts49(saved.contacts),
            next_id: saved.next_id,
            tombstones: saved.tombstones,
            courier: saved.courier,
            received: saved.received,
            share_card: saved.share_card,
            shared: saved.shared,
            dismissed_introduced: saved.dismissed_introduced,
            removed: saved.removed,
            paid_introduced: saved.paid_introduced,
            paid_requests: saved.paid_requests,
            payers: saved.payers,
        }
    }
}

/// Keyfile format 48, before paid introduced requests, the payments to
/// signed requests and the payers of told coins were recorded. Bincode
/// encodes fields positionally, so the new fields must be absent from the
/// decoder.
#[derive(Deserialize)]
pub(crate) struct Contacts48 {
    public: Option<u32>,
    contacts: Vec<Contact49>,
    next_id: ContactId,
    tombstones: Vec<Digest>,
    courier: Option<String>,
    received: Vec<ReceivedRequest>,
    share_card: bool,
    shared: Vec<SharedCard>,
    dismissed_introduced: Vec<(MailboxId, Digest)>,
    removed: Vec<Removed>,
}

impl From<Contacts48> for Contacts {
    fn from(saved: Contacts48) -> Self {
        Self {
            public: saved.public,
            contacts: contacts49(saved.contacts),
            next_id: saved.next_id,
            tombstones: saved.tombstones,
            courier: saved.courier,
            received: saved.received,
            share_card: saved.share_card,
            shared: saved.shared,
            dismissed_introduced: saved.dismissed_introduced,
            removed: saved.removed,
            paid_introduced: Vec::new(),
            paid_requests: Vec::new(),
            payers: Vec::new(),
        }
    }
}

/// Keyfile format 47, before contact removal was recorded. Bincode encodes
/// fields positionally, so the two new fields must be absent from the decoder.
#[derive(Deserialize)]
pub(crate) struct Contacts47 {
    public: Option<u32>,
    contacts: Vec<Contact49>,
    next_id: ContactId,
    tombstones: Vec<Digest>,
    courier: Option<String>,
    received: Vec<ReceivedRequest47>,
    share_card: bool,
    shared: Vec<SharedCard>,
    dismissed_introduced: Vec<(MailboxId, Digest)>,
}

#[derive(Deserialize)]
struct ReceivedRequest47 {
    hash: Digest,
    from: ContactId,
    request: Card,
    card: MailboxId,
    arrivals: Vec<Arrival>,
    received_at: u64,
    state: RequestState,
    changed_at: u64,
    decline_due: bool,
    contested: bool,
}

impl From<Contacts47> for Contacts {
    fn from(saved: Contacts47) -> Self {
        Self {
            public: saved.public,
            contacts: contacts49(saved.contacts),
            next_id: saved.next_id,
            tombstones: saved.tombstones,
            courier: saved.courier,
            received: saved
                .received
                .into_iter()
                .map(|request| ReceivedRequest {
                    hash: request.hash,
                    from: request.from,
                    request: request.request,
                    card: request.card,
                    arrivals: request.arrivals,
                    received_at: request.received_at,
                    state: request.state,
                    changed_at: request.changed_at,
                    decline_due: request.decline_due,
                    contested: request.contested,
                    dismissed_by_removal: false,
                })
                .collect(),
            share_card: saved.share_card,
            shared: saved.shared,
            dismissed_introduced: saved.dismissed_introduced,
            removed: Vec::new(),
            paid_introduced: Vec::new(),
            paid_requests: Vec::new(),
            payers: Vec::new(),
        }
    }
}

/// A card given with a payment: its blind index, and the courier it names,
/// where it is collected whatever the courier set since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SharedCard {
    index: u32,
    courier: String,
}

impl Contacts {
    pub fn public_card(&self) -> Option<u32> {
        self.public
    }

    /// Whether payments to non-contacts carry a card.
    pub fn share_card(&self) -> bool {
        self.share_card
    }

    pub(crate) fn set_share_card(&mut self, on: bool) {
        self.share_card = on;
    }

    /// Keep the card at `index`, naming `courier`, as one given with a payment.
    pub(crate) fn add_shared_card(&mut self, index: u32, courier: String) {
        self.shared.push(SharedCard { index, courier });
    }

    /// The courier the card given with a payment at `index` names, if it is one.
    pub fn shared_courier(&self, index: u32) -> Option<&String> {
        self.shared
            .iter()
            .find(|card| card.index == index)
            .map(|card| &card.courier)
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
    /// same peer ([`Contact::origin`]), and every contact removed, as the
    /// same removal. A contact removed only here must have been removed as
    /// the saved copy holds it ([`Removed::preserves`]). Removed contacts'
    /// routes are not compared: the copy that replaces a backup first takes
    /// over the backup's ([`Self::take_over_removed_routes`]).
    pub(crate) fn preserves_rotations(&self, saved: &Self) -> bool {
        if !saved
            .removed
            .iter()
            .all(|old| self.removed.iter().any(|r| r.same_removal(old)))
        {
            return false;
        }
        saved.contacts.iter().all(|contact| {
            let Some(later) = self.get(contact.id) else {
                // Removed since: its cards are still collected.
                return self
                    .removed
                    .iter()
                    .any(|removed| removed.preserves(contact));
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

    /// A saved removed contact must name an id this wallet gave out, which
    /// no other contact holds, and addresses it has issued.
    pub(crate) fn valid_removed(&self, addresses_issued: u32) -> bool {
        self.removed.iter().enumerate().all(|(i, r)| {
            r.id < self.next_id
                && !self.contacts.iter().any(|c| c.id == r.id)
                && !self.removed[..i].iter().any(|earlier| earlier.id == r.id)
                && r.indices().all(|index| index < addresses_issued)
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
        if self.public == Some(index) || self.shared_courier(index).is_some() {
            return Role::Public;
        }
        self.contacts
            .iter()
            .find(|c| c.keeps_mailbox(index))
            .map_or(Role::Other, |c| Role::Contact(c.id))
    }

    /// The couriers the mailbox at `index` is still collected at, with no
    /// expiry. An empty list means it has no courier; `None` means it was
    /// never kept for a removed contact.
    pub(crate) fn removed_couriers(&self, index: u32) -> Option<&[String]> {
        self.removed.iter().find_map(|r| r.couriers_at(index))
    }

    /// Take over from `theirs`, an earlier state of these contacts whose
    /// copy is about to be replaced, the routes it collects the mailboxes of
    /// each contact removed here at, `default` being the wallet's courier.
    /// The contact may post where that copy told it, which this one may
    /// never have learnt: another copy can have told it another courier, in
    /// the same second as this one's last update or later. Each mailbox of
    /// the record gains the couriers `theirs` collects that same mailbox at:
    /// those of its live contact ([`Contact::couriers`]) where this record
    /// preserves it ([`Removed::preserves`]), else those of its record of the
    /// same removal. A mailbox `theirs` did not hold gains nothing: a card
    /// issued after that copy, once the contact had moved to another
    /// courier, was never advertised at its routes, so it is never shown to
    /// them. Routes are only added, so a route taken over stays collected
    /// for good, even where the contact was since told another. True if any
    /// was added.
    pub(crate) fn take_over_removed_routes(
        &mut self,
        theirs: &Self,
        default: Option<&str>,
    ) -> bool {
        let shared = theirs.courier.as_deref().or(default);
        let mut added = false;
        for record in &mut self.removed {
            if let Some(contact) = theirs.get(record.id) {
                if !record.preserves(contact) {
                    continue;
                }
                for (card, &index) in record.cards.iter_mut().zip(&contact.mine) {
                    added |= add_routes(&mut card.couriers, contact.couriers(shared, index));
                }
                for (request, sent) in record.requests.iter_mut().zip(&contact.requests) {
                    let routes = contact.couriers(shared, sent.index);
                    added |= add_routes(&mut request.couriers, routes);
                }
            } else if let Some(old) = theirs.removed.iter().find(|old| old.same_removal(record)) {
                for (card, theirs) in record.cards.iter_mut().zip(&old.cards) {
                    added |= add_routes(
                        &mut card.couriers,
                        theirs.couriers.iter().map(String::as_str),
                    );
                }
                for (request, theirs) in record.requests.iter_mut().zip(&old.requests) {
                    let routes = theirs.couriers.iter().map(String::as_str);
                    added |= add_routes(&mut request.couriers, routes);
                }
            }
        }
        added
    }

    /// Remove contact `id` at `at`. Each of its mailboxes stays collected at
    /// the couriers it was collected at, `default` being the wallet's
    /// courier ([`Contact::couriers`]). The records of the requests it sent
    /// stay under its id, which no later contact takes: the open ones are
    /// dismissed for that contact alone, owing no decline, and their entries
    /// are to be deleted ([`Self::settled_arrivals`]); a decline still owed
    /// is dropped. The same request another contact sent stays as it stands.
    /// Returns whether the contact was found.
    pub(crate) fn remove(&mut self, id: ContactId, default: Option<&str>, at: u64) -> bool {
        let Some(position) = self.contacts.iter().position(|c| c.id == id) else {
            return false;
        };
        let contact = self.contacts.remove(position);
        let shared = self.courier.as_deref().or(default);
        self.removed.push(Removed::new(&contact, shared));
        Self::dismiss_removed_requests(&mut self.received, id, at);
        self.compact();
        true
    }

    /// Dismiss at `at` the open requests among `records` that contact `id`
    /// sent, for it alone, and drop the declines owed it.
    pub(crate) fn dismiss_removed_requests(
        records: &mut [ReceivedRequest],
        id: ContactId,
        at: u64,
    ) {
        for request in records.iter_mut().filter(|request| request.from == id) {
            if request
                .state
                .settle(&mut request.changed_at, RequestState::Dismissed, at)
            {
                request.dismissed_by_removal = true;
            }
            request.decline_due = false;
        }
    }

    /// Whether contact `id` was removed.
    pub fn is_removed(&self, id: ContactId) -> bool {
        self.removed.iter().any(|r| r.id == id)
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
            declined: Vec::new(),
            pending_rotation: None,
            applied_rotation: None,
            reply: None,
            key: None,
            introduced: None,
        });
        id
    }

    /// Owe contact `id` the acceptance `reply`.
    pub(crate) fn owe_reply(&mut self, id: ContactId, reply: PendingReply) {
        if let Some(contact) = self.get_mut(id) {
            contact.reply = Some(reply);
        }
    }

    /// The contacts whose acceptance waits to be posted
    /// ([`Contact::reply_pending`]).
    pub fn replies_due(&self) -> Vec<ContactId> {
        self.contacts
            .iter()
            .filter(|c| c.reply_pending())
            .map(|c| c.id)
            .collect()
    }

    /// The variant for the mailbox at `mailbox` of the acceptance owed
    /// contact `id` was taken by its courier.
    pub(crate) fn replied(&mut self, id: ContactId, mailbox: u32) {
        if let Some(variant) = self
            .get_mut(id)
            .and_then(|contact| contact.reply.as_mut())
            .and_then(|reply| reply.variants.iter_mut().find(|v| v.mailbox == mailbox))
        {
            variant.posted = true;
        }
    }

    /// `courier` listed the mailbox at `index` holding `held`, every entry
    /// it keeps there: an entry an acceptance variant answers at that
    /// courier and not among them is gone (deleted, or expired unread) and
    /// cannot be found again, so the variant no longer keeps it. Entries at
    /// other couriers are kept, so a listing that failed forgets nothing.
    pub(crate) fn keep_answered(&mut self, courier: &str, index: u32, held: &[Digest]) {
        self.retain_answered(courier, index, |answered| held.contains(answered));
    }

    /// Entry `entry` of the mailbox at `index` was deleted at `courier`, so
    /// no acceptance variant keeps it: it cannot be found again, and a
    /// courier no longer collected at would never list it gone.
    pub(crate) fn forget_answered(&mut self, courier: &str, index: u32, entry: &Digest) {
        self.retain_answered(courier, index, |answered| answered != entry);
    }

    /// Keep the entries at `courier` that the acceptance variants for the
    /// mailbox at `index` answer only where `keep` says so.
    fn retain_answered(&mut self, courier: &str, index: u32, keep: impl Fn(&Digest) -> bool) {
        for variant in self
            .contacts
            .iter_mut()
            .filter_map(|c| c.reply.as_mut())
            .flat_map(|reply| &mut reply.variants)
            .filter(|v| v.mailbox == index)
        {
            variant
                .answers
                .retain(|(at, answered)| at != courier || keep(answered));
        }
    }

    /// A message from contact `id`, authenticated under its card and a key
    /// the two share, reached a mailbox kept for it: a card of this wallet's
    /// for it, or the mailbox of a request sent it, each of which it learnt
    /// only from the acceptance or from a message authenticated under the
    /// card the acceptance gave. So it read the acceptance, whichever variant
    /// it found and whatever this wallet knows of the posts: the acceptance
    /// owed it, if any, is confirmed and ends, every variant with it.
    /// Whatever kind of message it is: an update, a request, a cancellation,
    /// a payment told who paid.
    pub(crate) fn heard_from(&mut self, id: ContactId) {
        if let Some(contact) = self.get_mut(id) {
            contact.reply = None;
        }
    }

    /// `key` is the key this wallet and contact `id` share: the one its
    /// acceptance of this wallet's introduction opened under, or that of the
    /// acceptance variant it was heard from under.
    pub(crate) fn agreed(&mut self, id: ContactId, key: [u8; 32]) {
        if let Some(contact) = self.get_mut(id) {
            contact.key = Some(SharedKey(key));
        }
    }

    /// Keep this wallet's encapsulation to the card pending contact `id`
    /// was added from.
    pub(crate) fn introduced(&mut self, id: ContactId, introduced: Introduced) {
        if let Some(contact) = self.get_mut(id) {
            contact.introduced = Some(introduced);
        }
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
        contact.introduced = None;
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

    /// Whether this wallet paid or dismissed the request with hash `hash`,
    /// so that it is ignored whoever sends it: a record of it says so, or the
    /// tombstone a dropped one left.
    pub fn is_dismissed(&self, hash: &Digest) -> bool {
        self.tombstones.contains(hash)
            || self
                .received
                .iter()
                .any(|r| r.hash == *hash && r.settles_for_everyone())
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

    /// Put back the requests listed as they were (`before`, from
    /// [`Self::received`]): the payment that marked some of them paid was
    /// unmade.
    pub(crate) fn restore_received(&mut self, before: Vec<ReceivedRequest>) {
        self.received = before;
    }

    /// Whether the request with hash `hash` from contact `from` is settled,
    /// to be ignored if it comes again: its record is no longer open, this
    /// wallet paid or dismissed it, that contact cancelled it, or that
    /// contact was removed.
    pub fn is_tombstoned(&self, hash: &Digest, from: ContactId) -> bool {
        self.is_dismissed(hash)
            || self.is_removed(from)
            || self
                .received_request(RequestId { hash: *hash, from })
                .is_some_and(|r| r.state != RequestState::Open)
            || self.get(from).is_some_and(|c| c.cancelled.contains(hash))
    }

    /// The requests contacts sent this wallet, oldest first, with how each
    /// stands: every open one, and the newest settled.
    pub fn received(&self) -> &[ReceivedRequest] {
        &self.received
    }

    /// The open requests contacts sent this wallet, oldest first: those to
    /// pay or dismiss.
    pub fn open_requests(&self) -> impl Iterator<Item = &ReceivedRequest> {
        self.received
            .iter()
            .filter(|r| r.state == RequestState::Open)
    }

    pub fn received_request(&self, id: RequestId) -> Option<&ReceivedRequest> {
        self.received.iter().find(|r| r.id() == id)
    }

    /// The record of the request with hash `hash` taken under the card with
    /// mailbox `card`: who sent it there is the contact that card's key
    /// authenticated then, whatever cards it holds now.
    pub fn recorded_under(&self, hash: &Digest, card: MailboxId) -> Option<&ReceivedRequest> {
        self.received
            .iter()
            .find(|r| r.hash == *hash && r.card == card)
    }

    /// Take `request`, with hash `hash`, sent by contact `from` under the
    /// card with mailbox `card` and found at `arrival`: a new record of it,
    /// open, or the arrival added to the record there is. Whether anything
    /// changed. The caller has checked it is not settled. A new record to a
    /// mailbox another contact's kept record is to, or one already
    /// contested, is contested, and so is every record to it.
    pub(crate) fn take_request(
        &mut self,
        request: &PaymentRequest,
        hash: Digest,
        from: ContactId,
        card: MailboxId,
        arrival: Arrival,
    ) -> bool {
        let id = RequestId { hash, from };
        if let Some(record) = self.received.iter_mut().find(|r| r.id() == id) {
            if record.arrivals.contains(&arrival) {
                return false;
            }
            record.arrivals.push(arrival);
            return true;
        }
        let mailbox = request.mailbox();
        let contested = self
            .received
            .iter()
            .any(|r| r.mailbox() == mailbox && (r.from != from || r.contested));
        if contested {
            for r in self.received.iter_mut().filter(|r| r.mailbox() == mailbox) {
                r.contested = true;
            }
        }
        self.received.push(ReceivedRequest {
            hash,
            from,
            request: Card(request.clone()),
            card,
            received_at: arrival.posted_at,
            changed_at: arrival.posted_at,
            arrivals: vec![arrival],
            state: RequestState::Open,
            decline_due: false,
            contested,
            dismissed_by_removal: false,
        });
        true
    }

    /// Whether a kept record to the mailbox `mailbox` is contested: several
    /// contacts sent requests to it.
    pub fn contested(&self, mailbox: MailboxId) -> bool {
        self.received
            .iter()
            .any(|r| r.contested && r.mailbox() == mailbox)
    }

    /// This wallet paid the request with hash `hash`: every record of it is
    /// paid, whatever it was, since the coin went; with no record, no
    /// contact sent it, and it leaves a tombstone.
    pub(crate) fn paid(&mut self, hash: Digest, at: u64) {
        for r in self.received.iter_mut().filter(|r| r.hash == hash) {
            r.state.settle(&mut r.changed_at, RequestState::Paid, at);
        }
        self.leave_tombstone(hash);
        self.compact();
    }

    /// The payment with history id `payment` paid the signed request with
    /// hash `hash`: kept as evidence of that payment
    /// ([`Self::request_payments`]) for as long as history keeps the
    /// payment, which is for good unless it is unmade
    /// ([`Self::unmade_payments`]). Once each.
    pub(crate) fn paid_by(&mut self, hash: Digest, payment: u64) {
        if !self.paid_requests.contains(&(hash, payment)) {
            self.paid_requests.push((hash, payment));
        }
    }

    /// The history ids of the payments this wallet made to the signed
    /// request with hash `hash` ([`Self::paid_by`]), oldest first, however
    /// many payments to other requests were made since. A
    /// request dismissed or declined has none, though its tombstone is a
    /// paid one's ([`Self::is_dismissed`]), and so does one whose mailbox
    /// was paid only for another request.
    pub fn request_payments(&self, hash: &Digest) -> impl Iterator<Item = u64> + '_ {
        let hash = *hash;
        self.paid_requests
            .iter()
            .filter(move |(h, _)| *h == hash)
            .map(|(_, id)| *id)
    }

    /// The contact `from` told this wallet it paid the coin with identifier
    /// `coin`: its card key authenticated the handoff. The first contact
    /// noted for a coin stays. Whether this noted it.
    pub(crate) fn note_payer(&mut self, coin: Digest, from: ContactId) -> bool {
        if self.payer(&coin).is_some() {
            return false;
        }
        self.payers.push((coin, from));
        true
    }

    /// Take back what [`Self::note_payer`] noted for the coin `coin`, whose
    /// handoff was then refused.
    pub(crate) fn forget_payer(&mut self, coin: &Digest) {
        self.payers.retain(|(c, _)| c != coin);
    }

    /// The contact that told this wallet it paid the coin with identifier
    /// `coin` ([`Self::note_payer`]), if any: still a contact or since
    /// removed (contact ids are never reused). `None` for a coin handed
    /// over anonymously, by file or link, or by anyone who is no contact.
    pub fn payer(&self, coin: &Digest) -> Option<ContactId> {
        self.payers
            .iter()
            .find(|(c, _)| c == coin)
            .map(|(_, from)| *from)
    }

    /// The payments from history id `from` on were unmade: they paid no
    /// request.
    pub(crate) fn unmade_payments(&mut self, from: u64) {
        self.paid_requests.retain(|(_, id)| *id < from);
    }

    /// This wallet dismissed the request with hash `hash`: every open record
    /// of it is dismissed, its contact owed a decline; a settled one stays
    /// as it was. With none paid or dismissed, it leaves a tombstone. The
    /// contacts owed a decline.
    pub(crate) fn dismissed(&mut self, hash: Digest, at: u64) -> Vec<ContactId> {
        let mut declined = Vec::new();
        for r in self.received.iter_mut().filter(|r| r.hash == hash) {
            if r.state
                .settle(&mut r.changed_at, RequestState::Dismissed, at)
            {
                r.decline_due = true;
                declined.push(r.from);
            }
        }
        self.leave_tombstone(hash);
        self.compact();
        declined
    }

    /// Contact `from` cancelled its request with hash `hash`: its record,
    /// if open, is cancelled; with none yet, the cancellation leaves the
    /// contact a tombstone, so the request is not listed if it comes later.
    /// Whether anything changed.
    pub(crate) fn cancelled(&mut self, from: ContactId, hash: Digest, at: u64) -> bool {
        let id = RequestId { hash, from };
        let changed = match self.received.iter_mut().find(|r| r.id() == id) {
            Some(r) => r
                .state
                .settle(&mut r.changed_at, RequestState::Cancelled, at),
            None => self.cancel_tombstone(from, hash),
        };
        self.compact();
        changed
    }

    /// The requests with hashes `hashes`, carried by the introduction from
    /// the card with mailbox `card`, which the user dismissed: recorded for
    /// that card alone, so that every copy of the wallet that reads this
    /// state, another tab's included, neither lists nor pays them from that
    /// introduction, while the same request listed from another sender
    /// stays as it is.
    pub(crate) fn dismissed_introduced(&mut self, card: MailboxId, hashes: &[Digest]) {
        for hash in hashes {
            let key = (card, *hash);
            if !self.dismissed_introduced.contains(&key) {
                self.dismissed_introduced.push(key);
                if self.dismissed_introduced.len() > TOMBSTONES_KEPT {
                    self.dismissed_introduced.remove(0);
                }
            }
        }
    }

    /// Record the requests `paid`, each carried by the introduction from the
    /// card with mailbox `card` and paid by this wallet, at `paid_at` each:
    /// a request already recorded, from any card ([`Self::paid_recorded`]),
    /// is kept as it was. None is ever dropped. Whether anything was
    /// recorded.
    pub(crate) fn record_paid_introduced(
        &mut self,
        card: MailboxId,
        paid: impl IntoIterator<Item = (PaymentRequest, u64, u64)>,
    ) -> bool {
        let mut recorded = false;
        for (request, posted_at, paid_at) in paid {
            let Ok(hash) = request.request_hash() else {
                continue;
            };
            if self.paid_recorded(&hash) {
                continue;
            }
            self.paid_introduced.push(PaidIntroduced {
                card,
                request: Card(request),
                posted_at,
                paid_at,
            });
            recorded = true;
        }
        recorded
    }

    /// Whether the request with hash `hash` is recorded as paid from an
    /// introduction, from any card: a request is recorded once, from the
    /// first card met carrying it, however many introducers forwarded it.
    /// The one identity recording ([`Self::record_paid_introduced`]) and the
    /// backup check ([`Self::preserves_requests`]) both go by.
    pub fn paid_recorded(&self, hash: &Digest) -> bool {
        self.paid_introduced.iter().any(|r| r.hash() == Some(*hash))
    }

    /// The requests introductions carried that this wallet paid, recorded as
    /// each introduction was dismissed as settled, oldest first.
    pub fn paid_introduced(&self) -> &[PaidIntroduced] {
        &self.paid_introduced
    }

    /// Whether the user dismissed the request with hash `hash` as the
    /// introduction from the card with mailbox `card` carried it.
    pub fn introduction_dismissed(&self, card: MailboxId, hash: &Digest) -> bool {
        self.dismissed_introduced.contains(&(card, *hash))
    }

    /// A tombstone for `hash`, settled for everyone, unless a record of it
    /// already says so.
    fn leave_tombstone(&mut self, hash: Digest) {
        if !self.is_dismissed(&hash) {
            keep_newest(&mut self.tombstones, hash, TOMBSTONES_KEPT);
        }
    }

    fn cancel_tombstone(&mut self, from: ContactId, hash: Digest) -> bool {
        match self.get_mut(from) {
            Some(contact) if !contact.cancelled.contains(&hash) => {
                keep_newest(&mut contact.cancelled, hash, CANCELLED_KEPT);
                true
            }
            _ => false,
        }
    }

    /// Past [`SETTLED_KEPT`] settled records, drop the oldest, each leaving
    /// its tombstone: a hash this wallet paid or dismissed, or one the
    /// contact cancelled, kept with it; one whose decline was sent also
    /// leaves the contact that hash among its declines. Open records,
    /// records whose decline is still owed, and records with entries not
    /// yet deleted ([`Self::entry_deleted`]) are never dropped: where those
    /// entries are is known only from the record.
    fn compact(&mut self) {
        let droppable = |r: &ReceivedRequest| {
            r.state != RequestState::Open && !r.decline_due && r.arrivals.is_empty()
        };
        let mut settled = self.received.iter().filter(|r| droppable(r)).count();
        while settled > SETTLED_KEPT {
            let at = self
                .received
                .iter()
                .position(droppable)
                .expect("a settled record");
            let dropped = self.received.remove(at);
            if dropped.settles_for_everyone() {
                self.leave_tombstone(dropped.hash);
                if dropped.state == RequestState::Dismissed
                    && let Some(contact) = self.get_mut(dropped.from)
                {
                    keep_newest(&mut contact.declined, dropped.hash, CANCELLED_KEPT);
                }
            } else {
                self.cancel_tombstone(dropped.from, dropped.hash);
            }
            settled -= 1;
        }
    }

    /// The couriers entries of requests still open were found at in the
    /// mailbox at `index`.
    pub fn arrival_couriers(&self, index: u32) -> impl Iterator<Item = &str> {
        self.open_requests()
            .flat_map(|r| &r.arrivals)
            .filter(move |a| a.index == index)
            .map(|a| a.courier.as_str())
    }

    /// Whether a settled request still has entries to delete.
    pub fn has_settled_arrivals(&self) -> bool {
        self.received
            .iter()
            .any(|r| r.state != RequestState::Open && !r.arrivals.is_empty())
    }

    /// The arrivals of settled requests, oldest record first: their entries
    /// are to be deleted from the courier. Each stays on its record until
    /// its deletion succeeds ([`Self::entry_deleted`]).
    pub fn settled_arrivals(&self) -> Vec<Arrival> {
        self.received
            .iter()
            .filter(|r| r.state != RequestState::Open)
            .flat_map(|r| r.arrivals.iter().cloned())
            .collect()
    }

    /// The entry `arrival` names, of a settled request, was deleted from its
    /// courier, or the courier answered that it is gone: it leaves the
    /// record, which may then be dropped past those kept.
    pub(crate) fn entry_deleted(&mut self, arrival: &Arrival) {
        for r in self
            .received
            .iter_mut()
            .filter(|r| r.state != RequestState::Open)
        {
            r.arrivals.retain(|a| a != arrival);
        }
        self.compact();
    }

    /// A newer copy of the wallet must hold every request this one, `saved`,
    /// holds, and may only have moved it on: an open one still recorded,
    /// open or settled, and a settled one settled as far, as a record or
    /// the tombstone its dropped record left. So no copy that missed a
    /// request, or a settlement, replaces the backup that has it: a request
    /// a contact sees open is never lost, and one paid or declined never
    /// comes back open. A decline owed is kept for its contact: the later
    /// copy holds that contact's record, settled (owing it still, or having
    /// sent it), or the tombstone its record left once the decline was sent
    /// or the contact cancelled the request. A copy that dismissed the same
    /// request having had it only from another contact owes this one
    /// nothing, and so does not replace the copy that does. A mailbox
    /// several contacts sent requests to stays contested: every record the
    /// later copy keeps to it is contested too, so a copy that never saw one
    /// of those requests cannot make another contact look like the only one
    /// that asked. Every request recorded as paid from an introduction is
    /// recorded in the later copy too, by its hash, from whichever card
    /// ([`Self::paid_recorded`]): a copy that never saw the record would lose
    /// the request's paid row once its courier entry is gone, and one that
    /// recorded it from another introducer's forward holds it all the same.
    pub(crate) fn preserves_requests(&self, saved: &Self) -> bool {
        saved.received.iter().all(|r| match r.state {
            RequestState::Open => {
                self.received_request(r.id()).is_some() || self.is_tombstoned(&r.hash, r.from)
            }
            RequestState::Dismissed if r.decline_due => {
                self.is_dismissed(&r.hash) && self.keeps_decline(r.id())
            }
            _ if r.settles_for_everyone() => self.is_dismissed(&r.hash),
            _ => self.is_tombstoned(&r.hash, r.from),
        }) && saved.tombstones.iter().all(|hash| self.is_dismissed(hash))
            // So do the requests dismissed with an introduction, by its card:
            // a copy that missed a dismissal would list them from it again.
            && saved
                .dismissed_introduced
                .iter()
                .all(|dismissed| self.dismissed_introduced.contains(dismissed))
            && saved
                .paid_introduced
                .iter()
                .filter_map(PaidIntroduced::hash)
                .all(|hash| self.paid_recorded(&hash))
            && saved.contacts.iter().all(|c| {
                c.cancelled
                    .iter()
                    .all(|hash| self.is_tombstoned(hash, c.id))
            })
            && saved
                .received
                .iter()
                .filter(|r| r.contested)
                .all(|r| self.keeps_contested(r.mailbox()))
    }

    /// Whether every record this copy keeps to the mailbox `mailbox`, which
    /// an earlier copy held contested, is contested here too.
    fn keeps_contested(&self, mailbox: MailboxId) -> bool {
        self.received
            .iter()
            .filter(|r| r.mailbox() == mailbox)
            .all(|r| r.contested)
    }

    /// Whether this copy accounts for a decline of request `id` an earlier
    /// copy owed: its record here is settled, owing the decline still or
    /// having sent it, or the contact's tombstones hold the hash, left when
    /// the record was dropped after the decline was sent or the contact
    /// cancelled the request; or the contact was removed, which drops it.
    fn keeps_decline(&self, id: RequestId) -> bool {
        self.is_removed(id.from)
            || self
                .received_request(id)
                .is_some_and(|r| r.state != RequestState::Open)
            || self
                .get(id.from)
                .is_some_and(|c| c.declined.contains(&id.hash) || c.cancelled.contains(&id.hash))
    }

    /// Drop the requests received and sent that ask more than
    /// [`MAX_MONEY`](glass_core::parameters::MAX_MONEY), which no coin can
    /// pay; dropping them all also drops any past 2^53 - 1, which a front end
    /// could not list. Only a keyfile or backup saved before request amounts
    /// were bounded holds one, since nothing reads or signs one now
    /// ([`PaymentRequest::decode`], [`PaymentRequest::signed`]).
    pub(crate) fn drop_unpayable_requests(&mut self) {
        self.received.retain(|r| r.request.is_payable());
        for contact in &mut self.contacts {
            contact.requests.retain(|r| r.request.is_payable());
        }
    }

    /// Each record names a contact, kept or removed, its hash is its
    /// request's, and its arrivals are in mailboxes of addresses issued.
    pub(crate) fn valid_requests(&self, addresses_issued: u32) -> bool {
        self.received.iter().all(|r| {
            (self.get(r.from).is_some() || self.is_removed(r.from))
                && r.request.0.request_hash().ok() == Some(r.hash)
                && r.arrivals.iter().all(|a| a.index < addresses_issued)
        })
    }

    /// Move the request sent to contact `id` with `hash` to `state`; whether
    /// it moved.
    pub(crate) fn settle_sent(
        &mut self,
        id: ContactId,
        hash: &Digest,
        state: RequestState,
        at: u64,
    ) -> bool {
        let Some(contact) = self.get_mut(id) else {
            return false;
        };
        let mut moved = false;
        for sent in &mut contact.requests {
            if sent.request.0.request_hash().ok().as_ref() == Some(hash) {
                moved |= sent.state.settle(&mut sent.changed_at, state, at);
            }
        }
        moved
    }

    /// Mark paid every request sent that is not yet, to whose address
    /// `paid` says a coin was credited; whether any moved.
    pub(crate) fn settle_paid(&mut self, paid: impl Fn(Address) -> bool, at: u64) -> bool {
        let mut moved = false;
        for sent in self.contacts.iter_mut().flat_map(|c| &mut c.requests) {
            if sent.state != RequestState::Paid && paid(sent.request.0.opening.address()) {
                moved |= sent
                    .state
                    .settle(&mut sent.changed_at, RequestState::Paid, at);
            }
        }
        moved
    }

    /// The contacts owed a decline.
    pub fn declines_due(&self) -> Vec<ContactId> {
        let mut due: Vec<ContactId> = self
            .received
            .iter()
            .filter(|r| r.decline_due)
            .map(|r| r.from)
            .filter(|id| self.get(*id).is_some_and(|c| !c.pending))
            .collect();
        due.sort_unstable();
        due.dedup();
        due
    }

    /// The hashes of the requests whose declines are owed contact `id`,
    /// oldest first.
    pub fn declines(&self, id: ContactId) -> Vec<Digest> {
        self.received
            .iter()
            .filter(|r| r.from == id && r.decline_due)
            .map(|r| r.hash)
            .collect()
    }

    /// The decline of the request with `hash` was sent to contact `id`.
    pub(crate) fn declined(&mut self, id: ContactId, hash: &Digest) {
        if let Some(r) = self
            .received
            .iter_mut()
            .find(|r| r.from == id && r.hash == *hash)
        {
            r.decline_due = false;
        }
        self.compact();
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

/// Add `hash` to `list`, oldest first, keeping the newest `kept`.
fn keep_newest(list: &mut Vec<Digest>, hash: Digest, kept: usize) {
    if !list.contains(&hash) {
        list.push(hash);
        if list.len() > kept {
            list.remove(0);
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

    /// A request paid keeps the payment that paid it, which a dismissal
    /// does not, though both leave the same tombstone; unmaking the payment
    /// takes it back, and later payments push out none.
    #[test]
    fn a_paid_request_keeps_its_payment_and_a_dismissed_one_none() {
        let mut contacts = Contacts::default();
        let (paid, dismissed) = ([1; 32], [2; 32]);
        contacts.paid(paid, 1);
        contacts.paid_by(paid, 4);
        contacts.dismissed(dismissed, 1);
        assert!(contacts.is_dismissed(&paid) && contacts.is_dismissed(&dismissed));
        assert_eq!(contacts.request_payments(&paid).collect::<Vec<_>>(), [4]);
        assert_eq!(contacts.request_payments(&dismissed).count(), 0);
        contacts.paid_by(paid, 4);
        contacts.paid_by(paid, 6);
        assert_eq!(contacts.request_payments(&paid).collect::<Vec<_>>(), [4, 6]);
        contacts.unmade_payments(5);
        assert_eq!(contacts.request_payments(&paid).collect::<Vec<_>>(), [4]);
        for n in 0..2 * SETTLED_KEPT as u64 {
            contacts.paid_by([3; 32], 10 + n);
        }
        assert_eq!(contacts.request_payments(&paid).collect::<Vec<_>>(), [4]);
        assert_eq!(
            contacts.request_payments(&[3; 32]).count(),
            2 * SETTLED_KEPT
        );
    }

    /// A paid introduced request is recorded once, from the first card that
    /// carried it, every one kept, and settles nothing for anyone else.
    #[test]
    fn paid_introduced_requests_are_recorded_once_and_all_kept() {
        let mut contacts = Contacts::default();
        let (one, two) = (card(1).mailbox(), card(2).mailbox());
        assert!(contacts.record_paid_introduced(one, [(card(3), 1, 2)]));
        // The same request again changes nothing, from the same card or,
        // forwarded, from another.
        assert!(!contacts.record_paid_introduced(one, [(card(3), 5, 6)]));
        assert!(!contacts.record_paid_introduced(two, [(card(3), 1, 2)]));
        assert_eq!(contacts.paid_introduced().len(), 1);
        assert_eq!(contacts.paid_introduced()[0].card, one);
        assert_eq!(contacts.paid_introduced()[0].paid_at, 2);
        // A record is no tombstone: it says nothing of the request's hash.
        assert!(!contacts.is_dismissed(&card(3).request_hash().unwrap()));
        let many = (0..SETTLED_KEPT as u8 + 1).map(|n| (card(n.wrapping_add(10)), 0, n as u64));
        assert!(contacts.record_paid_introduced(one, many));
        assert_eq!(contacts.paid_introduced().len(), SETTLED_KEPT + 2);
        assert_eq!(contacts.paid_introduced()[0].paid_at, 2);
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

    /// A removed contact's mailboxes keep their couriers, a copy without it
    /// is a later state of one with it, and the records of its requests
    /// stay under its id: the open one dismissed for it alone, the decline
    /// owed dropped, their entries to be deleted. Another contact's record of
    /// the same request stays open.
    #[test]
    fn a_removed_contact_keeps_its_mailboxes() {
        let mut contacts = Contacts::default();
        let id = contacts.add("bob".into(), card(1), 3, false, 0, None);
        let open = take(&mut contacts, 7, id, 3);
        let cancelled = take(&mut contacts, 8, id, 3);
        let declined = take(&mut contacts, 9, id, 3);
        let carol = contacts.add("carol".into(), card(2), 4, false, 0, None);
        assert_eq!(take(&mut contacts, 7, carol, 4), open);
        assert!(contacts.cancelled(id, cancelled, 1));
        assert_eq!(contacts.dismissed(declined, 2), [id]);
        let saved = contacts.clone();
        assert!(!contacts.remove(carol + 1, None, 5));
        assert!(contacts.remove(id, Some("http://courier.test"), 5));
        assert!(contacts.is_removed(id) && contacts.get(id).is_none());
        assert_eq!(contacts.role(3), Role::Other);
        assert_eq!(
            contacts.removed_couriers(3).unwrap(),
            ["http://courier.test"]
        );
        assert!(contacts.removed_couriers(4).is_none());
        let kept: Vec<_> = contacts
            .received()
            .iter()
            .map(|r| (r.from, r.state, r.changed_at, r.decline_due))
            .collect();
        assert_eq!(
            kept,
            [
                (id, RequestState::Dismissed, 5, false),
                (id, RequestState::Cancelled, 1, false),
                (id, RequestState::Dismissed, 2, false),
                (carol, RequestState::Open, 7, false),
            ]
        );
        assert!(contacts.declines_due().is_empty());
        assert_eq!(contacts.settled_arrivals().len(), 3);
        // Removed, the contact's requests are settled for it alone: Carol's
        // record of the same request stays open, and is taken if she sends it
        // again. One this wallet dismissed itself stays dismissed for all.
        assert!(contacts.is_tombstoned(&open, id) && !contacts.is_tombstoned(&open, carol));
        assert!(!contacts.is_dismissed(&open) && contacts.is_dismissed(&declined));
        assert!(contacts.is_tombstoned(&cancelled, id));
        assert!(contacts.preserves_rotations(&saved));
        assert!(contacts.preserves_requests(&saved));
        assert!(!saved.preserves_rotations(&contacts));
        // The next contact does not take its id.
        assert_ne!(contacts.add("eve".into(), card(5), 5, false, 0, None), id);
        // A keyfile's records and removed contacts name ids and addresses it
        // gave out.
        assert!(contacts.valid_requests(6) && contacts.valid_removed(6));
        assert!(!contacts.valid_removed(3));
        let mut reused = contacts.clone();
        reused.removed[0].id = reused.next_id;
        assert!(!reused.valid_removed(6));
        let mut twice = contacts.clone();
        twice.removed.push(twice.removed[0].clone());
        assert!(!twice.valid_removed(6));
        let mut live = contacts.clone();
        live.removed[0].id = live.contacts[0].id;
        assert!(!live.valid_removed(6));
    }

    /// A copy that removed a contact is a later state of a backup that still
    /// has it, whatever routes either copy told it and whenever: update
    /// times order one copy's updates, not another's. Before it replaces the
    /// backup it takes over the routes the backup collects at, each for the
    /// mailboxes the backup collects there. Its peer, card addresses and
    /// requests must still be the same.
    #[test]
    fn a_contact_removed_after_its_route_changed_preserves_the_backup() {
        let old = "http://old.test";
        let new = "http://new.test";
        let own = "http://request.test";
        let sent = |index, request| SentRequest {
            index,
            request: Card(request),
            created_at: 0,
            state: RequestState::Open,
            changed_at: 0,
        };
        let mut routed = request(8);
        routed.courier = Some(own.into());
        let mut saved = Contacts::default();
        let id = saved.add("bob".into(), card(1), 3, false, 0, Some(old.into()));
        saved.get_mut(id).unwrap().requests.push(sent(4, routed));
        saved
            .get_mut(id)
            .unwrap()
            .requests
            .push(sent(5, request(9)));

        // The backup's copy told the contact a new route; the copy that
        // removes it never learnt of that, though it sent an update as late.
        let mut told = saved.clone();
        let bob = told.get_mut(id).unwrap();
        bob.courier = Some(new.into());
        bob.told = Some(new.into());
        bob.sent_at = 1;
        let mut later = saved.clone();
        later.get_mut(id).unwrap().sent_at = 1;
        assert!(later.remove(id, None, 5));
        let routes =
            |contacts: &Contacts, index| contacts.removed_couriers(index).unwrap().to_vec();
        // Each mailbox keeps the routes it was collected at: a request's own
        // route stays with its address.
        assert_eq!(routes(&later, 3), [old]);
        assert_eq!(routes(&later, 4), [old, own]);
        assert_eq!(routes(&later, 5), [old]);
        assert!(later.preserves_rotations(&told));
        assert!(later.take_over_removed_routes(&told, None));
        assert_eq!(routes(&later, 3), [old, new]);
        assert_eq!(routes(&later, 4), [old, own, new]);
        assert_eq!(routes(&later, 5), [old, new]);
        assert!(!later.take_over_removed_routes(&told, None));
        assert!(later.preserves_rotations(&told));
        // A copy whose routes shrank with no update sent since (an
        // acknowledged rotation drops the routes it announced) precedes too.
        let mut shrunk = saved.clone();
        shrunk.get_mut(id).unwrap().told = None;
        assert!(shrunk.remove(id, None, 5));
        assert!(shrunk.removed_couriers(3).unwrap().is_empty());
        assert!(shrunk.preserves_rotations(&saved));

        // A backup that removed the contact too hands over the routes its
        // record keeps, and its record is the same removal.
        let mut removed_there = told.clone();
        assert!(removed_there.remove(id, None, 5));
        let mut stale = saved.clone();
        assert!(stale.remove(id, None, 5));
        assert!(stale.preserves_rotations(&removed_there));
        assert!(stale.take_over_removed_routes(&removed_there, None));
        assert_eq!(routes(&stale, 3), [old, new]);
        assert!(!stale.take_over_removed_routes(&removed_there, None));

        // While the contact is pending, its requests' routes take its
        // acceptance back to the cards, at removal and from a backup that
        // still has it pending.
        let mut pending = saved.clone();
        pending.get_mut(id).unwrap().pending = true;
        let mut removed_pending = pending.clone();
        assert!(removed_pending.remove(id, None, 5));
        assert_eq!(routes(&removed_pending, 3), [old, own]);
        assert_eq!(routes(&removed_pending, 5), [old]);
        let mut accepted = saved.clone();
        assert!(accepted.remove(id, None, 5));
        assert!(accepted.preserves_rotations(&pending));
        assert!(accepted.take_over_removed_routes(&pending, None));
        assert_eq!(routes(&accepted, 3), [old, own]);
        assert_eq!(routes(&accepted, 5), [old]);

        // Another peer, a lost card, or a request moved, lost, or another
        // at the same address does not precede.
        let mut other = later.clone();
        other.removed[0].origin = card(2).mailbox();
        assert!(!other.preserves_rotations(&saved));
        let mut card_lost = later.clone();
        card_lost.removed[0].cards.clear();
        assert!(!card_lost.preserves_rotations(&saved));
        let mut request_moved = later.clone();
        request_moved.removed[0].requests[0].index = 6;
        assert!(!request_moved.preserves_rotations(&saved));
        assert!(later.valid_removed(6) && !request_moved.valid_removed(6));
        let mut request_lost = later.clone();
        request_lost.removed[0].requests.clear();
        assert!(!request_lost.preserves_rotations(&saved));
        let mut diverged = saved.clone();
        diverged.get_mut(id).unwrap().requests[1].request = Card(request(10));
        assert!(diverged.remove(id, None, 5));
        assert!(!diverged.preserves_rotations(&saved));
        assert!(!later.preserves_rotations(&diverged));
        // Nor is a route taken over from a backup it does not precede.
        assert!(!diverged.take_over_removed_routes(&told, None));
    }

    /// A route taken over applies to the mailboxes the replaced backup
    /// collected there alone: a card issued after the contact moved to
    /// another courier is never collected at the courier it left, and a
    /// route the same removal elsewhere took over stays with its mailbox.
    #[test]
    fn a_route_taken_over_stays_with_the_mailboxes_that_used_it() {
        let old = "http://old.test";
        let new = "http://new.test";
        let mut saved = Contacts::default();
        let id = saved.add("bob".into(), card(1), 3, false, 0, Some(old.into()));
        saved.get_mut(id).unwrap().courier = Some(old.into());

        // A later copy moved the contact to a new courier with a new card,
        // then removed it.
        let mut moved = saved.clone();
        let bob = moved.get_mut(id).unwrap();
        bob.courier = Some(new.into());
        bob.told = Some(new.into());
        bob.mine.push(4);
        bob.sent_at = 1;
        let mut later = moved.clone();
        assert!(later.remove(id, None, 5));
        let routes =
            |contacts: &Contacts, index| contacts.removed_couriers(index).unwrap().to_vec();
        assert_eq!(routes(&later, 3), [new]);
        assert_eq!(routes(&later, 4), [new]);
        let fresh = later.clone();

        assert!(later.preserves_rotations(&saved));
        assert!(later.take_over_removed_routes(&saved, None));
        assert_eq!(routes(&later, 3), [new, old]);
        assert_eq!(routes(&later, 4), [new]);
        assert!(!later.take_over_removed_routes(&saved, None));
        assert!(later.valid_removed(5));

        // The same removal elsewhere hands over its routes mailbox by
        // mailbox, those it took over included.
        let mut other = fresh.clone();
        assert!(other.preserves_rotations(&later));
        assert!(other.take_over_removed_routes(&later, None));
        assert_eq!(routes(&other, 3), [new, old]);
        assert_eq!(routes(&other, 4), [new]);
        assert!(!other.take_over_removed_routes(&later, None));
        assert_eq!(other, later);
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

    /// An acceptance variant keeps an entry it answers while a listing of its
    /// mailbox at its courier holds it, so what it keeps is bounded by what
    /// couriers hold.
    #[test]
    fn an_answered_entry_is_kept_while_its_courier_lists_it() {
        let mut contacts = Contacts::default();
        let id = contacts.add("alice".into(), card(1), 3, false, 0, None);
        let variant = |mailbox, answers: &[(&str, u8)]| ReplyVariant {
            mailbox,
            envelope: Vec::new(),
            courier: "http://a.test".into(),
            answers: answers.iter().map(|&(c, e)| (c.into(), [e; 32])).collect(),
            posted: true,
            key: SharedKey([0; 32]),
        };
        contacts.owe_reply(
            id,
            PendingReply {
                recipient: card(1).opening,
                variants: vec![
                    variant(
                        3,
                        &[
                            ("http://a.test", 1),
                            ("http://b.test", 1),
                            ("http://a.test", 2),
                        ],
                    ),
                    variant(4, &[("http://a.test", 1)]),
                ],
                ct: Vec::new(),
                secret: SharedKey([0; 32]),
            },
        );
        contacts.keep_answered("http://a.test", 3, &[[2; 32], [5; 32]]);
        let reply = contacts.get(id).unwrap().reply.as_ref().unwrap();
        assert_eq!(
            reply.variants,
            vec![
                variant(3, &[("http://b.test", 1), ("http://a.test", 2)]),
                variant(4, &[("http://a.test", 1)]),
            ]
        );
    }

    /// One contact's cancellations cannot push out another's, or the paid
    /// and dismissed hashes.
    #[test]
    fn cancellations_do_not_evict_other_tombstones() {
        let mut contacts = Contacts::default();
        let id = contacts.add("bob".into(), card(1), 3, false, 0, None);
        contacts.paid([9; 32], 0);
        for n in 0..=CANCELLED_KEPT as u32 * 2 {
            contacts.cancelled(id, hash(n), 0);
        }
        assert!(contacts.is_tombstoned(&[9; 32], id));
        assert!(!contacts.is_tombstoned(&hash(0), id));
        assert!(contacts.is_tombstoned(&hash(CANCELLED_KEPT as u32 * 2), id));
    }

    /// A copy that missed a dismissal made with an introduction does not
    /// replace the backup that has it: it would list the request from that
    /// card again. The dismissal is that card's alone.
    #[test]
    fn a_later_copy_keeps_the_requests_dismissed_with_an_introduction() {
        let card = MailboxId([7; 32]);
        let older = Contacts::default();
        let mut saved = older.clone();
        saved.dismissed_introduced(card, &[hash(1)]);
        assert!(saved.introduction_dismissed(card, &hash(1)));
        assert!(!saved.introduction_dismissed(MailboxId([8; 32]), &hash(1)));
        assert!(
            !saved.is_dismissed(&hash(1)),
            "nobody else's listing of it is closed"
        );
        assert!(!older.preserves_requests(&saved));
        assert!(saved.preserves_requests(&older));
        assert!(saved.clone().preserves_requests(&saved));
    }

    #[test]
    fn tombstones_keep_the_newest() {
        let mut contacts = Contacts::default();
        for n in 0..=TOMBSTONES_KEPT as u32 {
            contacts.paid(hash(n), 0);
        }
        assert!(!contacts.is_tombstoned(&hash(0), 0));
        assert!(contacts.is_tombstoned(&hash(1), 0));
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
            contacts.paid(hash(n), 0);
        }
        let before = contacts.paid_tombstones().to_vec();
        // A new request pushes out 0; paying 0 again pushes out 1.
        contacts.paid(hash(u32::MAX), 0);
        contacts.paid(hash(0), 0);
        assert!(!contacts.is_tombstoned(&hash(1), 0));
        contacts.restore_tombstones(before.clone());
        assert_eq!(contacts.paid_tombstones(), &before[..]);
        // The next new request pushes out 0, as it would have, not 1.
        contacts.paid(hash(u32::MAX - 1), 0);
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
        contacts.cancelled(0, [1; 32], 0);
        assert!(contacts.is_tombstoned(&[1; 32], 0));
        assert!(!contacts.is_tombstoned(&[1; 32], 1));
        contacts.paid([2; 32], 0);
        assert!(contacts.is_tombstoned(&[2; 32], 0) && contacts.is_tombstoned(&[2; 32], 1));
    }

    fn hash(n: u32) -> Digest {
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&n.to_be_bytes());
        hash
    }

    /// A signed request of its own for each `n`.
    fn request(n: u32) -> PaymentRequest {
        let mut seed = [7; 32];
        seed[..4].copy_from_slice(&n.to_be_bytes());
        let key = IDSeed(seed).mailbox_key(0);
        let opening = MailboxOpening {
            key: key.derive_pubkey(),
            binding: seed,
        };
        PaymentRequest::new(Chain::Local, NetworkId::unbound(), opening, [3; 16])
            .signed(&key)
            .unwrap()
    }

    /// Take request `n` from contact `from`, found as entry `n` of the
    /// mailbox at `index`; its hash.
    fn take(contacts: &mut Contacts, n: u32, from: ContactId, index: u32) -> Digest {
        let request = request(n);
        let hash = request.request_hash().unwrap();
        let card = contacts.get(from).unwrap().card.0.mailbox();
        let arrival = Arrival {
            courier: "http://courier.test".into(),
            index,
            entry: [n as u8; 32],
            posted_at: n.into(),
        };
        assert!(contacts.take_request(&request, hash, from, card, arrival.clone()));
        // The same entry again changes nothing.
        assert!(!contacts.take_request(&request, hash, from, card, arrival));
        hash
    }

    /// However many requests arrive, every open one is kept, and so is a
    /// dismissed one until its decline is sent. Past the settled records
    /// kept, the oldest settled go once their entries are deleted, each
    /// leaving its tombstone: one this wallet paid or dismissed for
    /// everyone, one a contact cancelled for that contact.
    #[test]
    fn open_requests_are_never_dropped_and_settled_ones_leave_tombstones() {
        let mut contacts = Contacts::default();
        let alice = contacts.add("alice".into(), card(1), 3, false, 0, None);
        let bob = contacts.add("bob".into(), card(2), 4, false, 0, None);
        let n = SETTLED_KEPT as u32 * 2;
        let hashes: Vec<Digest> = (0..n).map(|i| take(&mut contacts, i, alice, 3)).collect();
        assert_eq!(contacts.open_requests().count(), n as usize);
        assert!(contacts.arrival_couriers(3).count() == n as usize);
        // Dismissed, with their declines owed: all are kept.
        for hash in &hashes[..SETTLED_KEPT + 10] {
            assert_eq!(contacts.dismissed(*hash, 1), vec![alice]);
        }
        assert_eq!(contacts.received().len(), n as usize);
        assert_eq!(contacts.declines(alice).len(), SETTLED_KEPT + 10);
        // Declined, and their entries deleted, the ten oldest go, leaving
        // tombstones for everyone, and their contact the hashes declined.
        for hash in &hashes[..SETTLED_KEPT + 10] {
            contacts.declined(alice, hash);
        }
        assert_eq!(contacts.received().len(), n as usize);
        assert_eq!(delete_settled(&mut contacts).len(), SETTLED_KEPT + 10);
        assert_eq!(contacts.received().len(), n as usize - 10);
        assert_eq!(contacts.get(alice).unwrap().declined, hashes[..10]);
        for hash in &hashes[..10] {
            assert!(
                contacts
                    .received_request(RequestId {
                        hash: *hash,
                        from: alice
                    })
                    .is_none()
            );
            assert!(contacts.is_dismissed(hash) && contacts.is_tombstoned(hash, bob));
        }
        // Five more settled, cancelled by Alice: the five oldest settled go.
        for hash in &hashes[SETTLED_KEPT + 10..SETTLED_KEPT + 15] {
            assert!(contacts.cancelled(alice, *hash, 2));
        }
        assert_eq!(delete_settled(&mut contacts).len(), 5);
        for hash in &hashes[10..15] {
            assert!(
                contacts
                    .received_request(RequestId {
                        hash: *hash,
                        from: alice
                    })
                    .is_none()
            );
        }
        assert_eq!(
            contacts
                .received()
                .iter()
                .filter(|r| r.state != RequestState::Open)
                .count(),
            SETTLED_KEPT
        );
        // The open ones are all there, and only theirs are collected.
        assert_eq!(
            contacts.open_requests().count(),
            n as usize - SETTLED_KEPT - 15
        );
        assert_eq!(
            contacts.arrival_couriers(3).count(),
            n as usize - SETTLED_KEPT - 15
        );
        // A cancellation of a request not listed yet leaves Alice a tombstone.
        assert!(contacts.cancelled(alice, hash(u32::MAX), 3));
        assert!(contacts.is_tombstoned(&hash(u32::MAX), alice));
        assert!(!contacts.is_tombstoned(&hash(u32::MAX), bob));
    }

    /// A newer copy keeps every request an older one holds and only moves
    /// it on: open to settled, never settled back to open, whether the older
    /// copy holds the settled record or the tombstone it left.
    #[test]
    fn a_newer_copy_keeps_every_request_and_settlement() {
        let mut saved = Contacts::default();
        let alice = saved.add("alice".into(), card(1), 3, false, 0, None);
        let open = take(&mut saved, 1, alice, 3);
        let other = take(&mut saved, 2, alice, 3);
        let mut later = saved.clone();
        assert!(later.preserves_requests(&saved));
        // A copy that never took the request loses it.
        let mut missing = Contacts::default();
        missing.add("alice".into(), card(1), 3, false, 0, None);
        take(&mut missing, 2, alice, 3);
        assert!(!missing.preserves_requests(&saved));
        // Settling it moves it on.
        later.paid(open, 5);
        assert!(later.preserves_requests(&saved));
        // The copy where it is still open does not move the settlement on.
        assert!(!saved.preserves_requests(&later));
        // Nor once the settled record is dropped for its tombstone.
        for n in 10..10 + SETTLED_KEPT as u32 + 1 {
            let hash = take(&mut later, n, alice, 3);
            later.cancelled(alice, hash, 6);
        }
        delete_settled(&mut later);
        assert!(
            later
                .received_request(RequestId {
                    hash: open,
                    from: alice
                })
                .is_none()
        );
        assert!(later.is_dismissed(&open));
        assert!(!saved.preserves_requests(&later));
        // A copy that holds the tombstone and the other request still open,
        // or settled, keeps them.
        let mut newer = later.clone();
        assert!(newer.preserves_requests(&later));
        newer.dismissed(other, 7);
        assert!(newer.preserves_requests(&later));
        assert!(!later.preserves_requests(&newer));
    }

    /// A newer copy keeps every decline owed, to the contact it is owed: one
    /// that dismissed the same request having had it only from another
    /// contact, and so never owed this one a decline, does not replace the
    /// copy that owes it. One that still owes it, sent it, or dropped the
    /// record once it was sent does.
    #[test]
    fn a_newer_copy_keeps_each_decline_owed_for_its_contact() {
        let mut base = Contacts::default();
        let alice = base.add("alice".into(), card(1), 3, false, 0, None);
        let carol = base.add("carol".into(), card(2), 4, false, 0, None);
        // One copy has the request from Alice and dismisses it, the decline
        // owed.
        let mut owing = base.clone();
        let hash = take(&mut owing, 1, alice, 3);
        assert_eq!(owing.dismissed(hash, 1), vec![alice]);
        // Another had it only from Carol, and dismissed it.
        let mut other = base.clone();
        take(&mut other, 1, carol, 4);
        other.dismissed(hash, 1);
        assert!(other.is_dismissed(&hash));
        assert!(!other.preserves_requests(&owing));
        // A later copy that still owes it, or sent it, keeps it.
        let mut later = owing.clone();
        assert!(later.preserves_requests(&owing));
        later.declined(alice, &hash);
        assert!(later.declines(alice).is_empty());
        assert!(later.preserves_requests(&owing));
        // So does one that dropped the record once the decline was sent.
        for n in 10..10 + SETTLED_KEPT as u32 + 1 {
            let hash = take(&mut later, n, carol, 4);
            later.cancelled(carol, hash, 2);
        }
        delete_settled(&mut later);
        assert!(
            later
                .received_request(RequestId { hash, from: alice })
                .is_none()
        );
        assert!(later.preserves_requests(&owing));
    }

    /// A settled record keeps where its messages were found until those
    /// entries are deleted: settling an old request past the settled
    /// records kept does not drop it before its entries are, nor does a
    /// deletion that failed, however many settle after it; it goes once a
    /// later deletion succeeds.
    #[test]
    fn a_settled_record_keeps_its_arrivals_until_they_are_deleted() {
        let mut contacts = Contacts::default();
        let alice = contacts.add("alice".into(), card(1), 3, false, 0, None);
        let old = take(&mut contacts, 0, alice, 3);
        for n in 1..=SETTLED_KEPT as u32 {
            let hash = take(&mut contacts, n, alice, 3);
            contacts.cancelled(alice, hash, 1);
        }
        assert_eq!(delete_settled(&mut contacts).len(), SETTLED_KEPT);
        assert_eq!(contacts.received().len(), SETTLED_KEPT + 1);
        // The oldest record, open, is settled: it is past the settled kept.
        contacts.cancelled(alice, old, 2);
        let old_id = RequestId {
            hash: old,
            from: alice,
        };
        assert!(contacts.received_request(old_id).is_some());
        // Its deletion fails: its entry stays listed, and the record stays,
        // however many others settle and are deleted after it.
        let [failed] = &contacts.settled_arrivals()[..] else {
            panic!("the old record's entry");
        };
        let failed = failed.clone();
        assert_eq!(failed.entry, [0; 32]);
        for n in SETTLED_KEPT as u32 + 1..SETTLED_KEPT as u32 + 6 {
            let hash = take(&mut contacts, n, alice, 3);
            contacts.cancelled(alice, hash, 3);
            for arrival in contacts.settled_arrivals() {
                if arrival != failed {
                    contacts.entry_deleted(&arrival);
                }
            }
        }
        assert!(contacts.received_request(old_id).is_some());
        assert_eq!(contacts.settled_arrivals(), vec![failed.clone()]);
        assert!(contacts.has_settled_arrivals());
        // Deleted by a later attempt, it goes, leaving its tombstone.
        contacts.entry_deleted(&failed);
        assert!(contacts.received_request(old_id).is_none());
        assert!(contacts.is_tombstoned(&old, alice));
        assert!(!contacts.has_settled_arrivals());
        assert_eq!(contacts.received().len(), SETTLED_KEPT);
    }

    /// A newer copy keeps a mailbox contested: one that holds a record to
    /// it uncontested, having never had the other contact's request,
    /// does not replace the copy that knows two contacts sent it. One that
    /// kept the flag does, also once the other contact's record is dropped.
    #[test]
    fn a_newer_copy_keeps_a_mailbox_contested() {
        let mut base = Contacts::default();
        let alice = base.add("alice".into(), card(1), 3, false, 0, None);
        let carol = base.add("carol".into(), card(2), 4, false, 0, None);
        let mailbox = request(1).mailbox();
        // The saved copy has Alice's invoice from her and forwarded by Carol.
        let mut saved = base.clone();
        let hash = take(&mut saved, 1, alice, 3);
        take(&mut saved, 1, carol, 4);
        assert!(saved.contested(mailbox));
        // A copy that heard Alice cancel before her request came, and had it
        // from Carol alone: Carol's record there is not contested.
        let mut lost = base.clone();
        assert!(lost.cancelled(alice, hash, 1));
        take(&mut lost, 1, carol, 4);
        assert!(!lost.contested(mailbox));
        assert!(!lost.preserves_requests(&saved));
        // A copy where Alice cancelled after both came keeps it contested.
        let mut kept = saved.clone();
        assert!(kept.cancelled(alice, hash, 1));
        assert!(kept.preserves_requests(&saved));
        // Also once Alice's record is dropped from the history.
        for n in 10..10 + SETTLED_KEPT as u32 + 1 {
            let other = take(&mut kept, n, alice, 3);
            kept.cancelled(alice, other, 2);
        }
        delete_settled(&mut kept);
        assert!(
            kept.received_request(RequestId { hash, from: alice })
                .is_none()
        );
        assert!(kept.contested(mailbox));
        assert!(kept.preserves_requests(&saved));
    }

    /// Delete the entries of every settled record, each deletion
    /// succeeding, as a pull's cleanup does: the arrivals deleted.
    fn delete_settled(contacts: &mut Contacts) -> Vec<Arrival> {
        let arrivals = contacts.settled_arrivals();
        for arrival in &arrivals {
            contacts.entry_deleted(arrival);
        }
        arrivals
    }
}
