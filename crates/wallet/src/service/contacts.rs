//! Contacts and authenticated courier messages (spec: Contact cards, Courier
//! messages): the public card, introductions, contact updates, and requests
//! between contacts. Receiving is [`WalletService::receive`]'s pull, which
//! opens each entry under the keys of the contact its mailbox is kept for.

use super::*;
use crate::contacts::{
    Accepted, AppliedRotation, Arrival, Card, Contact, PendingReply, PendingRotation, ReplyVariant,
    RequestState, SentRequest, SharedKey,
};
use crate::message::{keyed, seal_message_for};

/// An introduction posted to this wallet's public card: a card for the
/// wallet from someone who found its public card, waiting for the user to
/// accept or dismiss it. Every message in it is authenticated under the
/// key of its card: it comes from whoever holds that card, not from anyone
/// known. Introductions from one card are listed as one, with every request
/// they carried. Each entry keeps the mailbox and courier it was found at,
/// where it is collected and deleted, and under whose card's key the
/// acceptance goes. Kept for the session only: anyone can post to the
/// public card, so nothing a card no contact holds sends is saved before
/// the user accepts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Introduction {
    /// The sender's card for this wallet, the contact's card once accepted:
    /// the one the newest of its entries carried, which names the courier
    /// its sender named last, where the acceptance goes. The courier gives
    /// each entry of a mailbox a later time than those before it; of two
    /// entries in different mailboxes, or at different couriers, that share
    /// a second, the one found last.
    pub card: PaymentRequest,
    /// The ML-KEM key `card` commits to, which the acceptance is sealed
    /// under.
    pub(super) kem: Vec<u8>,
    /// When the courier took the first of them, in Unix seconds.
    pub posted_at: u64,
    /// The requests the card's holder asked this wallet to pay, oldest first.
    pub requests: Vec<IntroducedRequest>,
    /// The entries that carried no request.
    pub(super) bare: Vec<Arrival>,
    /// When the courier took the entry that carried `card`, in Unix seconds.
    pub(super) card_at: u64,
}

impl Introduction {
    /// Add the entry found at `arrival`, carrying `card`, which names a
    /// courier, and `request` if any: its card is kept, and names where the
    /// acceptance goes, if the courier took it no earlier than the newest.
    pub(super) fn take(
        &mut self,
        card: PaymentRequest,
        kem: Vec<u8>,
        request: Option<PaymentRequest>,
        arrival: Arrival,
    ) {
        if card.courier.is_some() && arrival.posted_at >= self.card_at {
            self.card_at = arrival.posted_at;
            self.card = card;
            self.kem = kem;
        }
        match request {
            Some(request) => match self.requests.iter_mut().find(|r| r.request == request) {
                Some(introduced) => introduced.arrivals.push(arrival),
                None => self.requests.push(IntroducedRequest {
                    request,
                    posted_at: arrival.posted_at,
                    arrivals: vec![arrival],
                }),
            },
            None => self.bare.push(arrival),
        }
    }

    /// Whether it carries exactly the requests with hashes `hashes`, no
    /// more and no fewer: what a caller that names the requests it saw
    /// checks before deleting them. No hashes name an introduction with no
    /// request.
    fn carries_exactly(&self, hashes: &[Digest]) -> bool {
        let carried: Vec<Digest> = self
            .requests
            .iter()
            .filter_map(|r| r.request.request_hash().ok())
            .collect();
        carried.len() == self.requests.len()
            && carried.len() == hashes.len()
            && carried.iter().all(|hash| hashes.contains(hash))
            && hashes.iter().all(|hash| carried.contains(hash))
    }

    /// Every entry it was found in.
    fn arrivals(&self) -> impl Iterator<Item = &Arrival> {
        self.bare
            .iter()
            .chain(self.requests.iter().flat_map(|r| &r.arrivals))
    }

    /// The blind indices of the mailboxes its entries were found in, in the
    /// order first found: the cards of this wallet's it was sent to.
    fn mailboxes(&self) -> Vec<u32> {
        let mut mailboxes = Vec::new();
        for arrival in self.arrivals() {
            if !mailboxes.contains(&arrival.index) {
                mailboxes.push(arrival.index);
            }
        }
        mailboxes
    }

    /// Forget the entries found in the mailbox at `index`, with the requests
    /// only they carried; whether any entry is left.
    fn drop_mailbox(&mut self, index: u32) -> bool {
        self.bare.retain(|a| a.index != index);
        for introduced in &mut self.requests {
            introduced.arrivals.retain(|a| a.index != index);
            if let Some(first) = introduced.arrivals.iter().map(|a| a.posted_at).min() {
                introduced.posted_at = first;
            }
        }
        self.requests.retain(|r| !r.arrivals.is_empty());
        let first = self.arrivals().map(|a| a.posted_at).min();
        if let Some(first) = first {
            self.posted_at = first;
        }
        first.is_some()
    }
}

/// A request that came with an introduction: it becomes a request from the
/// contact when the introduction is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntroducedRequest {
    pub request: PaymentRequest,
    /// When the courier took it, in Unix seconds.
    pub posted_at: u64,
    /// The entries that carried it.
    pub(super) arrivals: Vec<Arrival>,
}

/// The open requests sent to a contact that was removed
/// ([`WalletService::remove_contact`]), by request hash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemovedContact {
    /// Those cancelled first: the contact was told.
    pub cancelled: Vec<Digest>,
    /// Those dropped with nothing sent, since the contact could not be sent
    /// a message: it may still pay them.
    pub forgotten: Vec<Digest>,
}

impl<P: AccountProver> WalletService<P> {
    /// This wallet's contacts, oldest first.
    pub fn contacts(&self) -> &[Contact] {
        self.wallet.contacts().list()
    }

    /// The courier this wallet's cards name for every contact with none of
    /// its own, where the mailboxes kept for contacts are collected, if one
    /// was set ([`Self::set_contacts_courier`]).
    pub fn contacts_courier(&self) -> Option<&str> {
        self.wallet.contacts().courier().map(String::as_str)
    }

    pub fn contact(&self, id: ContactId) -> Result<&Contact, Error> {
        self.wallet
            .contacts()
            .get(id)
            .ok_or(Error::NoSuchContact(id))
    }

    /// The card of the contact `id`: the signed request its user gave this
    /// wallet, or its latest update brought, to pay or ask it.
    pub fn contact_card(&self, id: ContactId) -> Result<PaymentRequest, Error> {
        Ok(self.contact(id)?.card.0.clone())
    }

    /// Change what the wallet calls contact `id`.
    pub async fn rename_contact(&mut self, id: ContactId, name: String) -> Result<(), Error> {
        self.settle().await?;
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(id)
            .ok_or(Error::NoSuchContact(id))?;
        contact.name = name;
        self.persist().await
    }

    /// Remove contact `id`, cancelling first the open requests sent to it
    /// ([`Self::cancel_contact_request`]), so that it no longer offers to
    /// pay them: it is told of each cancellation, and of nothing else. Each
    /// cancellation is sent and saved before the next. If one cannot be
    /// sent, the contact is not removed ([`Error::ContactNotRemoved`]): it
    /// stays as it was, the requests cancelled so far cancelled, and a later
    /// call cancels the rest. A contact that cannot be sent a message, one
    /// that has not accepted, shares no key with this wallet or whose card
    /// names no courier, is removed with
    /// nothing sent: the open requests sent to it are forgotten, and it may
    /// still pay them. Returns which requests were cancelled or forgotten.
    /// The cancellations are sent under this wallet's current card for the
    /// contact, so a card rotation it has not acknowledged is posted again
    /// first: a contact that missed it could not authenticate them.
    ///
    /// Every address the contact was given (this wallet's cards for it and
    /// the addresses of the requests sent to it) stays issued and is
    /// collected for good, with no expiry, each at the couriers it was
    /// collected at when the contact was removed ([`Contact::couriers`]),
    /// whatever courier the wallet moves to later, so a payment to one still
    /// arrives, as an anonymous one: its attribution is no longer checked,
    /// and any other message there no longer opens. The requests it sent
    /// stay in [`Self::received_requests`], under its id: the open ones are
    /// dismissed for it alone, undeclined, and their entries deleted from
    /// the courier; the same request another contact sent stays open. A card
    /// rotation still awaiting its acknowledgement, the declines and the
    /// update owed are dropped.
    ///
    /// The open requests are also dismissed in the saved state of an
    /// interrupted payment, so undoing that payment does not reopen them.
    /// While a payment is interrupted no settled request's entries are
    /// deleted, since undoing it can reopen a request it paid.
    ///
    /// The next backup ([`Self::back_up`]) reads the stored backup before it
    /// replaces it, even one this session uploaded, and takes over the
    /// routes it collects the contact's mailboxes at.
    pub async fn remove_contact(&mut self, id: ContactId) -> Result<RemovedContact, Error> {
        self.settle().await?;
        let contact = self.contact(id)?;
        let reachable =
            !contact.pending && contact.key.is_some() && contact.card.0.courier.is_some();
        let open: Vec<Digest> = contact
            .requests
            .iter()
            .filter(|sent| sent.state == RequestState::Open)
            .filter_map(|sent| sent.request.0.request_hash().ok())
            .collect();
        if reachable {
            let failed = |cause| Error::ContactNotRemoved {
                id,
                cause: Box::new(cause),
            };
            if !open.is_empty() && contact.pending_rotation.is_some() {
                // A cancellation uses the new card. Its recipient needs the update first.
                self.post_rotation(id).await.map_err(failed)?;
            }
            for request_hash in &open {
                self.cancel_contact_request(id, *request_hash)
                    .await
                    .map_err(failed)?;
            }
        }
        let at = self.now().unwrap_or(0);
        let before = self.wallet.clone();
        self.wallet
            .remove_contact(id, self.network.courier.as_deref(), at);
        // Forget which backup this session uploaded last: the next upload
        // reads the stored backup and takes over the routes it collects the
        // contact's mailboxes at, as another session's would. Uploading
        // over it unread would drop a route this session told the contact
        // before it last backed up and has moved off since, where the
        // contact may still post. Forgotten before the save, since a save
        // that fails can keep the removal; if it undoes the removal, the
        // next upload only reads the stored backup once more.
        self.backed_up = None;
        self.backup_due = true;
        self.persist_or_restore(before).await?;
        self.unconfirmed_contact_saves.remove(&id);
        self.unconfirmed_loaded_rotations.remove(&id);
        // Other contacts may have requests whose payment can still be rolled back.
        if self.wallet.interrupted_payment().is_none() {
            self.forget_requests().await;
        }
        Ok(if reachable {
            RemovedContact {
                cancelled: open,
                forgotten: Vec::new(),
            }
        } else {
            RemovedContact {
                cancelled: Vec::new(),
                forgotten: open,
            }
        })
    }

    /// The introductions waiting for a decision, oldest first: what the last
    /// courier pulls found on the public card, the newest
    /// [`INTRODUCTIONS_KEPT`] kept for the session.
    pub fn introductions(&self) -> &[Introduction] {
        &self.introductions
    }

    /// A signed card for the address at `index`, naming `courier`, else the
    /// courier set for every contact ([`Self::set_contacts_courier`]), else
    /// this wallet's own.
    pub(super) fn card_at(
        &self,
        index: u32,
        courier: Option<&String>,
    ) -> Result<PaymentRequest, Error> {
        Ok(self.wallet.signed_card(
            self.network.chain,
            index,
            courier
                .or(self.wallet.contacts().courier())
                .or(self.network.courier.as_ref())
                .cloned(),
        )?)
    }

    /// The public card: a signed any-amount request on an issued address,
    /// which the first call issues. Others can introduce themselves to it.
    pub async fn public_card(&mut self) -> Result<PaymentRequest, Error> {
        self.settle().await?;
        let index = match self.wallet.contacts().public_card() {
            Some(index) => index,
            None => self.issue_public_card().await?,
        };
        self.card_at(index, None)
    }

    /// Move the public card to a fresh address, for instance after spam:
    /// cards shared before go stale, and what is posted to their addresses
    /// is still collected, but its introductions are no longer taken. The
    /// introduction entries found on it are dropped, with the requests only
    /// they carried (those this wallet paid recorded as paid first, saved
    /// with the new card), and an introduction with none left goes; entries
    /// found on cards given with payments stay listed.
    pub async fn rotate_public_card(&mut self) -> Result<PaymentRequest, Error> {
        self.settle().await?;
        let retired = self.wallet.contacts().public_card();
        // The requests only the retired card's entries carried go, and a
        // later pull deletes those entries unlisted: those this wallet paid
        // are recorded first ([`Self::record_paid_from`]), held by the save
        // that issues the new card.
        if let Some(retired) = retired {
            let dropped: Vec<(MailboxId, Vec<IntroducedRequest>)> = self
                .introductions
                .iter()
                .map(|i| {
                    let only: Vec<_> = i
                        .requests
                        .iter()
                        .filter(|r| r.arrivals.iter().all(|a| a.index == retired))
                        .cloned()
                        .collect();
                    (i.card.mailbox(), only)
                })
                .collect();
            for (card, requests) in dropped {
                self.record_paid_from(card, &requests);
            }
        }
        let index = self.issue_public_card().await?;
        if let Some(retired) = retired {
            self.introductions.retain_mut(|i| i.drop_mailbox(retired));
        }
        self.card_at(index, None)
    }

    async fn issue_public_card(&mut self) -> Result<u32, Error> {
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        self.wallet.contacts_mut().set_public_card(index);
        self.persist().await?;
        Ok(index)
    }

    /// Why `card` cannot be held as a contact's card, if it cannot: a card
    /// is a request for this network marked as a card (which names no amount
    /// or memo) that commits to an ML-KEM key, at a mailbox that is not this
    /// wallet's own. The one check
    /// of every card a contact is given or moves to: added, accepted or
    /// applied from an update, and of the cards introductions and payments
    /// carry.
    pub(super) fn card_refused(&self, card: &PaymentRequest) -> Option<Error> {
        if card
            .check_scope(self.network.chain, self.network.id())
            .is_err()
        {
            return Some(Error::WrongNetwork);
        }
        if !card.card {
            return Some(Error::NotACard);
        }
        // The pair's key is agreed under the key the card commits to: a
        // card from before cards carried one cannot be a contact's.
        if card.kem.is_none() {
            return Some(Error::CardWithoutKey);
        }
        if self.wallet.index_of_mailbox(card.mailbox()).is_some() {
            return Some(Error::OwnCard);
        }
        None
    }

    fn check_card(&self, card: &PaymentRequest) -> Result<(), Error> {
        if let Some(refused) = self.card_refused(card) {
            return Err(refused);
        }
        self.check_request(card)?;
        if let Some(contact) = self.wallet.contacts().holding(card.mailbox()) {
            return Err(Error::AlreadyContact(contact.id));
        }
        Ok(())
    }

    /// Add the owner of `card`, their public card, as contact `name`: issue a
    /// fresh address as this wallet's card for them. Nothing is sent: they
    /// can be paid at once, and learn of this wallet when it asks them for a
    /// payment ([`Self::send_contact_request`]). The contact is pending until
    /// they accept and are heard from under the key the two then share
    /// ([`Self::take_acceptance`]).
    pub async fn add_contact(
        &mut self,
        name: String,
        card: &PaymentRequest,
    ) -> Result<ContactId, Error> {
        self.settle().await?;
        self.check_card(card)?;
        card.courier.as_ref().ok_or(Error::NoCourier)?;
        // The card it will be sent names a courier, or nothing could be sent to it.
        if self
            .wallet
            .contacts()
            .courier()
            .or(self.network.courier.as_ref())
            .is_none()
        {
            return Err(Error::NoCourier);
        }
        // The address issued as this wallet's card for it and the contact
        // are saved together.
        let before = self.wallet.clone();
        let address = self.wallet.new_address();
        let index = self.wallet.index_of_address(address).expect("just issued");
        let told = match self.card_at(index, None) {
            Ok(card) => card.courier,
            Err(e) => {
                self.wallet = before;
                return Err(e);
            }
        };
        let id = self
            .wallet
            .contacts_mut()
            .add(name, card.clone(), index, true, 0, told);
        self.persist_or_restore(before).await?;
        Ok(id)
    }

    /// Accept the introduction from the card with mailbox `card` as contact
    /// `name`: issue a fresh address as this wallet's card for them, and reply with an
    /// acceptance carrying it, sealed under a key only the holder of the
    /// ML-KEM key their card commits to derives, and authenticated under the
    /// card the introduction was sent to, whose ML-KEM key it carries. They
    /// answer it under the key the two then share, and take the card once
    /// this wallet answers that in turn ([`Self::send_contact_updates`]). The
    /// contact, the requests the introduction carried and the reply, sealed,
    /// are saved together before anything is sent, so the introducer never
    /// hears of an acceptance a reopen would not have. A failed save sends
    /// nothing, and the introduction is still listed unless the contact is
    /// kept in memory (storage could not be read back). The reply is then
    /// posted; if it cannot be, the contact stands and the reply waits,
    /// posted unchanged by a later pull ([`Self::send_replies`]). It is owed
    /// until the contact confirms it ([`Contact::acceptance_unconfirmed`]).
    pub async fn accept_introduction(
        &mut self,
        card: MailboxId,
        name: String,
    ) -> Result<ContactId, Error> {
        self.settle().await?;
        let introduction = self
            .introductions
            .iter()
            .find(|i| i.card.mailbox() == card)
            .ok_or(Error::NoSuchIntroduction)?
            .clone();
        self.check_card(&introduction.card)?;
        introduction.card.courier.as_ref().ok_or(Error::NoCourier)?;
        let before = self.wallet.clone();
        let (id, gone) = match self.take_introduction(&introduction, name) {
            Ok(taken) => taken,
            Err(e) => {
                self.wallet = before;
                return Err(e);
            }
        };
        let saved = self.persist_or_restore(before).await;
        if self.contact(id).is_ok() {
            self.introductions.retain(|i| i.card != introduction.card);
        }
        saved?;
        let _ = self.send_reply(id).await;
        for arrival in gone {
            self.delete_entry(&arrival.courier, arrival.index, &arrival.entry)
                .await;
        }
        Ok(id)
    }

    /// In memory, the contact `introduction` makes, named `name`: a fresh
    /// address as this wallet's card for it, the requests it carried, each
    /// with every entry that carried it, and the acceptance owed it. The new
    /// contact's id, and the entries to delete once that is saved: those
    /// that carried no request, or one settled already, recorded as paid
    /// from this introduction if this wallet paid it.
    fn take_introduction(
        &mut self,
        introduction: &Introduction,
        name: String,
    ) -> Result<(ContactId, Vec<Arrival>), Error> {
        let courier = introduction.card.courier.clone().ok_or(Error::NoCourier)?;
        let address = self.wallet.new_address();
        let index = self.wallet.index_of_address(address).expect("just issued");
        let time = self.now().unwrap_or(0).max(1);
        let mine = self.card_at(index, None)?;
        // The introducer answers the acceptance at the courier this card
        // names: with none, the two would never share a key.
        let told = Some(mine.courier.clone().ok_or(Error::NoCourier)?);
        // One encapsulation to the introducer's key for every variant: the
        // key the two come to share is derived from it.
        let (ct, secret) = encapsulate(
            &introduction.kem,
            &mut rand::make_rng::<rand::rngs::StdRng>(),
        )
        .ok_or(courier::ClientError::Malformed)?;
        let key = accept_key(
            &introduction.card.mailbox(),
            &kem_commitment(&introduction.kem),
            &ct,
            &secret,
        );
        // Under the key of each card it was sent to, the public card or one
        // given with a payment: the introducer opens the acceptance only
        // under the card of this wallet's it holds, which is the one its own
        // introductions went to, whichever mailbox was pulled first. Each
        // variant answers the entries of its own mailbox, which only another
        // entry there asks for again.
        let mut variants = Vec::new();
        for mailbox in introduction.mailboxes() {
            let answers = introduction
                .arrivals()
                .filter(|a| a.index == mailbox)
                .map(|a| (a.courier.clone(), a.entry))
                .collect();
            variants.push(ReplyVariant {
                mailbox,
                envelope: self.seal_acceptance(
                    &introduction.card.opening,
                    mailbox,
                    &key,
                    &ct,
                    mine.clone(),
                    time,
                )?,
                courier: courier.clone(),
                answers,
                posted: false,
            });
        }
        let contacts = self.wallet.contacts_mut();
        let id = contacts.add(name, introduction.card.clone(), index, false, time, told);
        contacts.owe_reply(
            id,
            PendingReply {
                recipient: introduction.card.opening,
                variants,
                key: SharedKey(key),
                ct,
            },
        );
        // The requests it carried are the contact's now, recorded with every
        // entry that carried them, each in its own mailbox, where they stay
        // until settled.
        // One settled already goes: if this wallet paid it, it is recorded as
        // paid from this introduction ([`Self::paid_records`]), saved with
        // the contact before its entries are deleted, so its history
        // outlives them; it is not the contact's, so it is listed once.
        let mut gone = introduction.bare.clone();
        let mut settled = Vec::new();
        let card = introduction.card.mailbox();
        for introduced in &introduction.requests {
            let hash = introduced.request.request_hash().map_err(Error::Request)?;
            if contacts.is_tombstoned(&hash, id) {
                gone.extend(introduced.arrivals.iter().cloned());
                settled.push(introduced.clone());
                continue;
            }
            for arrival in &introduced.arrivals {
                contacts.take_request(&introduced.request, hash, id, card, arrival.clone());
            }
        }
        self.record_paid_from(card, &settled);
        Ok((id, gone))
    }

    /// The acceptance of an introduction from the card `to` opens, as the
    /// variant authenticated under this wallet's card at `mailbox`: `mine`,
    /// this wallet's card for the introducer, sent at `time`, and that
    /// card's ML-KEM key, sealed under `key` behind the encapsulation `ct`
    /// it derives from.
    fn seal_acceptance(
        &self,
        to: &MailboxOpening,
        mailbox: u32,
        key: &[u8; 32],
        ct: &[u8],
        mine: PaymentRequest,
        time: u64,
    ) -> Result<Vec<u8>, Error> {
        let sender = Sender {
            key: self.wallet.mailbox_key(mailbox),
            shared: Some(*key),
        };
        let acceptance = CourierMessage::<P>::Acceptance {
            card: mine,
            time,
            kem: self.wallet.contact_kem_key(mailbox).public(),
        };
        let envelope = seal_message_for(self.network.chain.hrp(), to, Some(&sender), &acceptance)
            .ok_or(courier::ClientError::Unsendable)?;
        Ok(keyed(ct, &envelope))
    }

    /// Post the variants of the acceptance owed contact `id` that wait to be
    /// posted, once storage is known to hold the contact it answers for (a
    /// save that succeeded, not one storage merely reads back): each at the
    /// courier it names, and recorded as posted once the courier took it.
    /// The first failure is returned.
    async fn send_reply(&mut self, id: ContactId) -> Result<(), Error> {
        self.ensure_saved().await?;
        let Some(reply) = self.contact(id)?.reply.clone() else {
            return Ok(());
        };
        let mut failed = None;
        let mut taken = false;
        for variant in reply.variants.iter().filter(|v| !v.posted) {
            let posted = match self.courier_client(&variant.courier) {
                Ok(client) => client
                    .post(&reply.recipient, &variant.envelope)
                    .await
                    .map_err(Error::from),
                Err(e) => Err(e),
            };
            match posted {
                Ok(_) => {
                    self.wallet.contacts_mut().replied(id, variant.mailbox);
                    taken = true;
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        if taken {
            self.persist().await?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// Post every variant of an acceptance waiting to be posted, the same
    /// envelope each time: the introducer applies it once. The first failure
    /// is returned after the rest were tried; each one failed for waits.
    pub async fn send_replies(&mut self) -> Result<(), Error> {
        self.settle().await?;
        let mut failed = None;
        for id in self.wallet.contacts().replies_due() {
            if let Err(e) = self.send_reply(id).await {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// A fresh introduction (its entry not taken before) from `card`, the
    /// card contact `id` was accepted from and still holds, found at
    /// `arrival`, while the contact has not confirmed the acceptance: its
    /// sender would not introduce itself again had it read it, and a courier
    /// can lose an acceptance it took (an entry that expired unread). So the
    /// variant for that mailbox, the one its sender opens under the card it
    /// posted to, is sealed afresh, as an update carrying this wallet's
    /// current card for the contact, and posted again at the courier the
    /// introduction names; the other mailboxes' variants stay as they are,
    /// since the sender may hold any of those cards. An entry the variant
    /// answers already (courier, mailbox and entry), found again by a later
    /// session because its deletion failed, asks for nothing; any other does,
    /// whatever time the courier lists it under, which says nothing here: a
    /// courier lists an entry by the entries it still holds, so one posted
    /// after an answered one was deleted can be listed no later than it.
    /// Nothing compares this wallet's clock or another mailbox's entries
    /// either, so an acceptance the sender may still be about to read is
    /// posted again: the sender applies one and leaves the other unopened.
    /// The variant keeps each entry it answers until it is deleted, or a
    /// pull's listing of the mailbox at that courier no longer holds it,
    /// deleted or expired ([`Self::delete_entry`], [`Self::pull`]). Taking
    /// the entry saves this, and the pull posts it at its end
    /// ([`Self::send_answers`]).
    pub(super) fn answer_introduction(
        &mut self,
        id: ContactId,
        card: &PaymentRequest,
        arrival: &Arrival,
    ) -> Result<(), Error> {
        let contact = self.contact(id)?;
        let courier = card.courier.as_deref().ok_or(Error::NoCourier)?;
        // Confirmed, or never owed (a contact this wallet added): no
        // acceptance is. One that answered the acceptance still introduces
        // itself until it hears from this wallet under the key the two
        // share: it is owed an update.
        let Some(reply) = &contact.reply else {
            if contact.key.is_some() {
                self.wallet.contacts_mut().set_due(id, true);
            }
            return Ok(());
        };
        let answered = (arrival.courier.clone(), arrival.entry);
        let owed = reply.variants.iter().find(|v| v.mailbox == arrival.index);
        if owed.is_some_and(|v| v.answers.contains(&answered)) {
            return Ok(());
        }
        let mut answers = owed.map(|v| v.answers.clone()).unwrap_or_default();
        answers.push(answered);
        let mailbox = arrival.index;
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        let mine = self.card_at(contact.my_card(), contact.courier.as_ref())?;
        let variant = ReplyVariant {
            mailbox,
            envelope: self.seal_acceptance(
                &card.opening,
                mailbox,
                &reply.key.0,
                &reply.ct,
                mine,
                time,
            )?,
            courier: courier.to_owned(),
            answers,
            posted: false,
        };
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(id)
            .expect("known contact");
        contact.sent_at = time;
        let variants = &mut contact.reply.as_mut().expect("owed").variants;
        match variants.iter_mut().find(|v| v.mailbox == mailbox) {
            Some(owed) => *owed = variant,
            None => variants.push(variant),
        }
        if !self.answered.contains(&id) {
            self.answered.push(id);
        }
        Ok(())
    }

    /// Post the acceptance variants this pull's introductions asked for
    /// again, each once storage is known to hold it.
    pub(super) async fn send_answers(&mut self) {
        for id in std::mem::take(&mut self.answered) {
            let _ = self.send_reply(id).await;
        }
    }

    /// Dismiss the introduction from the card with mailbox `card`, with the
    /// requests it carried, if it carries exactly the requests with hashes
    /// `hashes` (those the caller showed the user; none for an introduction
    /// with no request): they are deleted from the courier, each entry in
    /// the mailbox it was found in, and not offered again. Checked in the
    /// same call that deletes its entries, so a request that arrived since
    /// the caller looked, one the user never saw, is not deleted with the
    /// rest: the call returns false and deletes nothing, for the caller to
    /// show the introduction as it is and ask again.
    pub async fn dismiss_introduction(
        &mut self,
        card: MailboxId,
        hashes: &[Digest],
    ) -> Result<bool, Error> {
        self.settle().await?;
        let at = self
            .introductions
            .iter()
            .position(|i| i.card.mailbox() == card)
            .ok_or(Error::NoSuchIntroduction)?;
        if !self.introductions[at].carries_exactly(hashes) {
            return Ok(false);
        }
        // Its requests are recorded as dismissed, and saved, before anything
        // is deleted: another copy of the wallet (another tab) still showing
        // the introduction reads the record when the save reaches it, and
        // pays none of them from its listing ([`Self::pay`]'s `listed`).
        // Those this wallet paid are recorded as paid from it in the same
        // save ([`Self::paid_records`]), so their history outlives the
        // entries.
        if !hashes.is_empty() {
            let requests = self.introductions[at].requests.clone();
            let before = self.wallet.clone();
            self.wallet
                .contacts_mut()
                .dismissed_introduced(card, hashes);
            self.record_paid_from(card, &requests);
            self.persist_or_restore(before).await?;
        }
        let introduction = self.introductions.remove(at);
        for arrival in introduction.arrivals() {
            self.delete_entry(&arrival.courier, arrival.index, &arrival.entry)
                .await;
        }
        Ok(true)
    }

    /// What to record of the requests `requests` an introduction carried
    /// that this wallet paid ([`crate::contacts::Contacts::record_paid_introduced`]),
    /// before they or their entries are dropped: each request with a payment
    /// made to it ([`Self::payments_to_request`]) other than one a payment
    /// still under way may unmake ([`Wallet::interrupted_payment`]), and of
    /// which no record is kept yet, from any card
    /// ([`crate::contacts::Contacts::paid_recorded`]: the same request
    /// another introducer forwarded is listed once); with when the courier took it
    /// and when it was paid, the newest such payment's time. Confirmation is
    /// not required: the record says only that this wallet paid that
    /// request, and the payment's own row says how it stands.
    pub(super) fn paid_records<'a>(
        &self,
        requests: impl IntoIterator<Item = &'a IntroducedRequest>,
    ) -> Vec<(PaymentRequest, u64, u64)> {
        let now = self.now().unwrap_or(0);
        let under_way = self.wallet.interrupted_payment().unwrap_or(&[]);
        requests
            .into_iter()
            .filter_map(|r| {
                if r.request
                    .request_hash()
                    .is_ok_and(|hash| self.wallet.contacts().paid_recorded(&hash))
                {
                    return None;
                }
                let payments: Vec<u64> = self
                    .payments_to_request(&r.request)
                    .into_iter()
                    .filter(|id| !under_way.contains(id))
                    .collect();
                if payments.is_empty() {
                    return None;
                }
                let paid_at = payments
                    .iter()
                    .filter_map(|id| self.wallet.history()[*id as usize].timestamp)
                    .max()
                    .unwrap_or(now);
                Some((r.request.clone(), r.posted_at, paid_at))
            })
            .collect()
    }

    /// Record, in memory, each of `requests` that the introduction from the
    /// card with mailbox `card` carried and this wallet paid
    /// ([`Self::paid_records`]): the one way every path that drops an
    /// introduction, its requests or their courier entries keeps a paid
    /// request's history, called before the drop. The caller's save holds
    /// the record, and no courier entry is deleted before storage holds it
    /// ([`Self::delete_entry`]). Whether anything was recorded.
    pub(super) fn record_paid_from(
        &mut self,
        card: MailboxId,
        requests: &[IntroducedRequest],
    ) -> bool {
        let paid = self.paid_records(requests);
        self.wallet
            .contacts_mut()
            .record_paid_introduced(card, paid)
    }

    /// Whether the request `request` is one [`Self::paid_records`] would
    /// record: this wallet paid it and no record of it is kept yet.
    pub(super) fn paid_unrecorded(&self, request: &PaymentRequest) -> bool {
        let met = IntroducedRequest {
            request: request.clone(),
            posted_at: 0,
            arrivals: Vec::new(),
        };
        !self.paid_records(std::slice::from_ref(&met)).is_empty()
    }

    /// [`Self::record_paid_from`] for the request `request`, posted at
    /// `posted_at`, met in a courier entry the pull is about to delete
    /// unlisted.
    pub(super) fn record_paid_entry(
        &mut self,
        card: MailboxId,
        request: &PaymentRequest,
        posted_at: u64,
    ) -> bool {
        let met = IntroducedRequest {
            request: request.clone(),
            posted_at,
            arrivals: Vec::new(),
        };
        self.record_paid_from(card, std::slice::from_ref(&met))
    }

    /// Whether this wallet paid the introduced request `request` itself: a
    /// payment it made to that very signed request is still in history
    /// ([`Self::payments_to_request`]). A request declined or dismissed is
    /// not paid, though its tombstone is a paid one's, and neither is one
    /// whose mailbox was paid only for another request, earlier or later.
    pub fn paid_introduced(&self, request: &IntroducedRequest) -> bool {
        !self.payments_to_request(&request.request).is_empty()
    }

    /// Whether the introduced request `request` is settled: paid by this
    /// wallet ([`Self::paid_introduced`]) and every payment it made to that
    /// request ([`Self::payments_to_request`]) confirmed; another payment to
    /// the same mailbox, confirmed or not, says nothing of it. What
    /// [`Self::dismiss_settled_introduction`] requires of each request;
    /// front ends read it to decide when to ask.
    pub fn settled_introduced(&self, request: &IntroducedRequest) -> bool {
        let payments = self.payments_to_request(&request.request);
        !payments.is_empty()
            && payments.iter().all(|id| {
                self.wallet.history()[*id as usize].confirmation
                    == crate::history::Confirmation::Confirmed
            })
    }

    /// Dismiss the introduction from the card with mailbox `card` once it has
    /// nothing left to decide: it carries exactly the requests with hashes
    /// `hashes` (those the caller saw), each paid by this wallet
    /// and settled ([`Self::settled_introduced`]). Checked in the
    /// same call that deletes its entries, so a request that arrived since
    /// the caller looked keeps all its entries. Returns true if the settled
    /// requests were removed. Entries carrying only a contact invitation
    /// remain for the user to accept or dismiss. Each request is recorded as
    /// paid from this introduction ([`crate::contacts::Contacts::paid_introduced`])
    /// and saved before any entry is deleted; a save that fails is undone
    /// and returns the error, deleting nothing.
    pub async fn dismiss_settled_introduction(
        &mut self,
        card: MailboxId,
        hashes: &[Digest],
    ) -> Result<bool, Error> {
        self.settle().await?;
        let Some(index) = self
            .introductions
            .iter()
            .position(|i| i.card.mailbox() == card)
        else {
            return Ok(false);
        };
        let introduction = &self.introductions[index];
        let exact = !introduction.requests.is_empty() && introduction.carries_exactly(hashes);
        if !exact
            || !introduction
                .requests
                .iter()
                .all(|r| self.settled_introduced(r))
        {
            return Ok(false);
        }
        // Each request is recorded as paid from this introduction, and saved,
        // before anything is deleted: a reload that finds the entries gone
        // still lists what was paid.
        let requests = self.introductions[index].requests.clone();
        let before = self.wallet.clone();
        if self.record_paid_from(card, &requests) {
            self.persist_or_restore(before).await?;
        }
        // A standalone contact invitation remains for the user to accept or dismiss.
        let introduction = &mut self.introductions[index];
        let requests = std::mem::take(&mut introduction.requests);
        if let Some(first) = introduction.bare.iter().map(|a| a.posted_at).min() {
            introduction.posted_at = first;
        } else {
            self.introductions.remove(index);
        }
        for arrival in requests.into_iter().flat_map(|request| request.arrivals) {
            self.delete_entry(&arrival.courier, arrival.index, &arrival.entry)
                .await;
        }
        Ok(true)
    }

    /// Delete entry `entry` of the mailbox at blind index `index` at
    /// `courier`, the one way every courier entry is deleted: only once
    /// storage is known to hold the wallet as it is ([`Self::ensure_saved`]),
    /// since what made the entry deletable (a settlement, a contact, a
    /// public card's rotation that a reopened keyfile holds) must survive a
    /// reload that would find the entry gone. Whether it is gone: deleted,
    /// or answered as absent (a courier deletes an absent entry all the same,
    /// and `404` or `410` says it is gone), or at a URL no client can be made
    /// for, where nothing could ever delete it. A failed save, or any other
    /// failure, says nothing: the entry stays, to be taken or deleted again
    /// later. Best effort where nothing records it, since a copy that stays
    /// is refused or taken again. An entry gone is no longer kept by an
    /// acceptance variant that answers it, since a courier no longer
    /// collected at would never list it gone; the next save holds that: at
    /// the end of the pull that deleted it, or of the next pull if nothing
    /// else saves first ([`Self::receive`]).
    pub(super) async fn delete_entry(&mut self, courier: &str, index: u32, entry: &Digest) -> bool {
        if self.ensure_saved().await.is_err() {
            return false;
        }
        let gone = match self.courier_client(courier) {
            Err(_) => true,
            Ok(client) => match client.delete(&self.mailbox(index), entry).await {
                Ok(()) => true,
                Err(courier::ClientError::Rejected { status, .. }) => matches!(status, 404 | 410),
                Err(_) => false,
            },
        };
        if gone {
            self.wallet
                .contacts_mut()
                .forget_answered(courier, index, entry);
        }
        gone
    }

    /// The contact `id`, if it has accepted the introduction: the only ones a
    /// message authenticated under a card can be sent to.
    fn confirmed(&self, id: ContactId) -> Result<&Contact, Error> {
        let contact = self.contact(id)?;
        if contact.pending {
            return Err(Error::ContactPending(id));
        }
        Ok(contact)
    }

    /// Send `message` to contact `id`'s current card, authenticated under
    /// this wallet's current card for it and the key the two share: not
    /// before the contact has answered this wallet's acceptance of its
    /// introduction ([`Error::ContactUnconfirmed`]).
    async fn send_to_contact(
        &mut self,
        id: ContactId,
        message: &CourierMessage<P>,
    ) -> Result<(), Error> {
        // A message sealed under a card still being rotated in, or sent to
        // a card applied from the peer's rotation, depends on that rotation:
        // the peer takes a request or cancellation at its new card as an
        // acknowledgement. Confirm such state a reopened keyfile held first.
        let rotating = self
            .contact(id)
            .is_ok_and(|c| c.pending_rotation.is_some() || c.applied_rotation.is_some());
        if rotating {
            self.ensure_rotation_durable(id).await?;
        } else {
            self.ensure_contact_durable(id).await?;
        }
        let contact = self.confirmed(id)?;
        let card = &contact.card.0;
        let sender = Sender {
            key: self.wallet.mailbox_key(contact.my_card()),
            shared: Some(*contact.shared().ok_or(Error::ContactUnconfirmed(id))?),
        };
        self.courier_client(card.courier.as_ref().ok_or(Error::NoCourier)?)?
            .send(&card.opening, Some(&sender), message)
            .await?;
        Ok(())
    }

    /// Ask contact `id` for `amount` (any amount if `None`): a signed request
    /// on a fresh address naming the courier this wallet's cards for it name,
    /// which counts as one of this wallet's cards for the contact, sent
    /// authenticated. The contact lists it with the contact's name. Before
    /// the contact has accepted, it goes in an introduction posted to their
    /// public card, with this wallet's card for them: they decide whether to
    /// accept and pay, or only add this wallet, and must accept first to
    /// follow it up. Each request made while still pending is sent so.
    pub async fn send_contact_request(
        &mut self,
        id: ContactId,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        self.settle().await?;
        let contact = self.contact(id)?;
        if contact.card.0.courier.is_none() {
            return Err(Error::NoCourier);
        }
        let courier = contact
            .courier
            .clone()
            .or(self.wallet.contacts().courier().cloned())
            .or(self.network.courier.clone());
        // An introduction carries this wallet's card for the contact, which
        // the contact refuses unless it names a courier to answer at.
        if contact.pending && courier.is_none() {
            return Err(Error::NoCourier);
        }
        // Nothing can be sent it yet, so no address is issued for a request
        // that would not go.
        if !contact.pending && contact.shared().is_none() {
            return Err(Error::ContactUnconfirmed(id));
        }
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let request =
            self.wallet
                .signed_request(self.network.chain, index, courier, amount, memo)?;
        let pending = self.contact(id)?.pending;
        if pending {
            let contact = self.contact(id)?;
            let card = self.card_at(contact.my_card(), contact.courier.as_ref())?;
            let introduction = CourierMessage::<P>::Introduction {
                card,
                request: Some(Box::new(request.clone())),
                attribution: Vec::new(),
                kem: self.wallet.contact_kem_key(contact.my_card()).public(),
            };
            let public = &contact.card.0;
            self.courier_client(public.courier.as_ref().ok_or(Error::NoCourier)?)?
                .send(
                    &public.opening,
                    Some(&Sender::card(self.wallet.mailbox_key(contact.my_card()))),
                    &introduction,
                )
                .await?;
        } else {
            self.send_to_contact(
                id,
                &CourierMessage::<P>::Request {
                    request: request.clone(),
                },
            )
            .await?;
        }
        let created_at = self.now().unwrap_or(0);
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(id)
            .expect("known contact");
        // The introduction's card, like the request, names this courier: the
        // contact posts its acceptance there, and pays the request there.
        if pending {
            contact.told = request.courier.clone();
        }
        contact.requests.push(SentRequest {
            index,
            request: Card(request.clone()),
            created_at,
            state: RequestState::Open,
            changed_at: created_at,
        });
        self.persist().await?;
        Ok(request)
    }

    /// Take back a request sent to contact `id`, named by its request hash:
    /// the contact is told, and no longer offers to pay it. Not while the
    /// contact is pending ([`Error::ContactPending`]): the public card takes
    /// introductions only, so one carrying a request cannot be withdrawn.
    pub async fn cancel_contact_request(
        &mut self,
        id: ContactId,
        request_hash: Digest,
    ) -> Result<(), Error> {
        self.settle().await?;
        let sent = self
            .confirmed(id)?
            .requests
            .iter()
            .any(|sent| sent.request.0.request_hash().ok() == Some(request_hash));
        if !sent {
            return Err(Error::NoSuchRequest);
        }
        self.send_to_contact(id, &CourierMessage::<P>::Cancel { request_hash })
            .await?;
        let at = self.now().unwrap_or(0);
        self.wallet
            .contacts_mut()
            .settle_sent(id, &request_hash, RequestState::Cancelled, at);
        self.persist().await
    }

    /// Stop offering the request with hash `request_hash` and ignore it if
    /// it is posted again: every contact's record of it that is open is
    /// dismissed, its entries deleted from the courier, and each contact that
    /// sent it is sent a decline of it. The dismissal stands if a decline
    /// cannot be sent now: it is owed, saved with the record, and sent by a
    /// later pull ([`Self::send_declines`]). A request paid or seen cancelled
    /// is dealt with the same way, but declined to no one; one no contact
    /// sent is tombstoned. A dismissal whose save fails is undone, or kept
    /// here unsaved when storage cannot be read back
    /// ([`Self::persist_or_restore`]); either way no entry is deleted and no
    /// decline sent until a save holds it.
    pub async fn dismiss_request(&mut self, request_hash: Digest) -> Result<(), Error> {
        self.settle().await?;
        let at = self.now().unwrap_or(0);
        let before = self.wallet.clone();
        self.wallet.contacts_mut().dismissed(request_hash, at);
        self.persist_or_restore(before).await?;
        self.forget_requests().await;
        let _ = self.send_declines().await;
        Ok(())
    }

    /// Send every contact the declines it is owed, each cleared by its send;
    /// the first failure is returned after the rest were tried. Nothing is
    /// sent unless storage is known to hold the dismissals owing them, so a
    /// contact is never told of one a reopen would not have.
    pub async fn send_declines(&mut self) -> Result<(), Error> {
        self.settle().await?;
        if self.wallet.contacts().declines_due().is_empty() {
            return Ok(());
        }
        self.ensure_saved().await?;
        let mut failed = None;
        for id in self.wallet.contacts().declines_due() {
            for request_hash in self.wallet.contacts().declines(id).to_vec() {
                let sent = self
                    .send_to_contact(id, &CourierMessage::Decline { request_hash })
                    .await;
                match sent {
                    Ok(()) => {
                        self.wallet.contacts_mut().declined(id, &request_hash);
                        self.persist().await?;
                    }
                    Err(e) => {
                        failed.get_or_insert(e);
                        break;
                    }
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Record that `request` was paid, by the payment with history id
    /// `payment`: a signed one only, since a bare address has no hash worth
    /// keeping. Every record of it is paid, one no contact sent is
    /// tombstoned, and the payment is kept as the one that paid it
    /// ([`crate::contacts::Contacts::request_payments`]). Saved with the
    /// payment.
    pub(super) fn tombstone_paid(&mut self, request: &PaymentRequest, payment: u64) {
        if request.signature.is_some()
            && let Ok(hash) = request.request_hash()
        {
            let at = self.now().unwrap_or(0);
            let contacts = self.wallet.contacts_mut();
            contacts.paid(hash, at);
            contacts.paid_by(hash, payment);
        }
    }

    /// Delete the entries of the requests settled since from the courier,
    /// each in the mailbox it was found in. Run once the settlement can no
    /// longer be unmade, and only once storage is known to hold it, saving
    /// the wallet first unless it is: with a save failing, nothing is
    /// deleted, so a reopened wallet that lists the request open still finds
    /// its entries. An entry leaves its record only once it is gone
    /// ([`Self::delete_entry`]): one whose deletion failed stays recorded,
    /// its record with it, and is tried again by a later pull, also after a
    /// save and a reopen, since the record may be the only thing left that
    /// names its courier. Past one failure at a courier, its other entries
    /// wait for the next pull. What the deletions leave is saved at the end
    /// of the pull that made them ([`Self::receive`]); made outside a pull (a
    /// dismissal owing no decline, a payment), with the wallet's next change
    /// or by the next pull. Until then a reopened wallet still records those
    /// entries and finds them gone, and a backup holds the keyfile storage
    /// holds, never this ([`Self::back_up`]).
    pub(super) async fn forget_requests(&mut self) {
        if !self.wallet.contacts().has_settled_arrivals() || self.ensure_saved().await.is_err() {
            return;
        }
        let mut failed: Vec<String> = Vec::new();
        let mut gone = Vec::new();
        for arrival in self.wallet.contacts().settled_arrivals() {
            if failed.contains(&arrival.courier) {
                continue;
            }
            if self
                .delete_entry(&arrival.courier, arrival.index, &arrival.entry)
                .await
            {
                gone.push(arrival);
            } else {
                failed.push(arrival.courier);
            }
        }
        for arrival in &gone {
            self.wallet.contacts_mut().entry_deleted(arrival);
        }
    }

    /// Send contact `id` an update: this wallet's current card for it, and
    /// the time, later than any update sent it before. Authenticated under
    /// that card. To a contact whose acceptance this wallet took and has
    /// not heard from since, the update answers the acceptance
    /// ([`Self::send_answer`]).
    async fn send_contact_update(&mut self, id: ContactId) -> Result<(), Error> {
        if self.contact(id)?.pending {
            return self.send_answer(id).await;
        }
        let contact = self.confirmed(id)?;
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        let card = self.card_at(contact.my_card(), contact.courier.as_ref())?;
        let told = card.courier.clone();
        if contact.pending_rotation.is_some() {
            // The peer may learn this route even if the POST reports an
            // error. Collect it alongside the earlier advertised routes.
            let before = self.wallet.clone();
            let contact = self.wallet.contacts_mut().get_mut(id).expect("confirmed");
            if let Some(courier) = told.as_deref() {
                contact
                    .pending_rotation
                    .as_mut()
                    .expect("pending rotation")
                    .keep_courier(courier);
            }
            contact.sent_at = time;
            self.persist_contact_state(id, before).await?;
        }
        self.send_to_contact(id, &CourierMessage::<P>::ContactUpdate { card, time })
            .await?;
        let contact = self.wallet.contacts_mut().get_mut(id).expect("confirmed");
        contact.sent_at = time;
        contact.told = told;
        contact.due = false;
        self.persist().await
    }

    /// Answer the acceptance taken from pending contact `id`: an update
    /// to the card the acceptance carried, sealed under the key the two
    /// share behind this wallet's encapsulation to the ML-KEM key the
    /// contact's public card commits to. Only that card's owner derives the
    /// key, so only it reads the update, and its first message under the key
    /// shows the acceptance was its.
    async fn send_answer(&mut self, id: ContactId) -> Result<(), Error> {
        self.ensure_contact_durable(id).await?;
        // The answer carries this wallet's encapsulation, which storage must
        // be known to hold: a reopen without it would answer the acceptance
        // under another key than the one the contact already derived.
        self.ensure_saved().await?;
        let contact = self.contact(id)?;
        let (Some(accepted), Some(shared)) = (&contact.accepted, contact.shared()) else {
            return Err(Error::ContactPending(id));
        };
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        let card = self.card_at(contact.my_card(), contact.courier.as_ref())?;
        let told = card.courier.clone();
        let to = &accepted.card.0;
        let sender = Sender {
            key: self.wallet.mailbox_key(contact.my_card()),
            shared: Some(*shared),
        };
        let envelope = seal_message_for(
            self.network.chain.hrp(),
            &to.opening,
            Some(&sender),
            &CourierMessage::<P>::ContactUpdate { card, time },
        )
        .ok_or(courier::ClientError::Unsendable)?;
        self.courier_client(to.courier.as_ref().ok_or(Error::NoCourier)?)?
            .post(&to.opening, &keyed(&accepted.ct, &envelope))
            .await?;
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(id)
            .expect("known contact");
        contact.sent_at = time;
        contact.told = told;
        contact.due = false;
        self.persist().await
    }

    /// Keep the acceptance pending contact `from` sent: its card for this
    /// wallet, sent at `time`, and `kem`, the ML-KEM key its public card
    /// commits to, opened under `half`. This wallet encapsulates to that
    /// key, which gives the key the two share, and owes the contact its
    /// answer ([`Self::send_answer`]). The acceptance again (its sender has
    /// not had the answer) asks for the answer again, under the same key.
    /// One under another key replaces the one kept, whatever times the two
    /// state: nothing yet shows who sent either, so a time one of them
    /// chose decides nothing, and the acceptor that accepts afresh is
    /// answered under the key it now holds. One that does not carry the key
    /// the public card commits to, or carries a card that is none, names no
    /// courier to answer at, or is another contact's, is ignored.
    pub(super) fn take_acceptance(
        &mut self,
        from: ContactId,
        card: PaymentRequest,
        time: u64,
        kem: &[u8],
        half: [u8; 32],
    ) -> Result<(), Error> {
        let contact = self.contact(from)?;
        let public = &contact.card.0;
        let commitment = kem_commitment(kem);
        if !contact.pending
            || public.kem != Some(commitment)
            || self.card_refused(&card).is_some()
            || card.courier.is_none()
            || self
                .wallet
                .contacts()
                .holding(card.mailbox())
                .is_some_and(|c| c.id != from)
        {
            return Ok(());
        }
        let again = contact
            .accepted
            .as_ref()
            .filter(|accepted| accepted.half.0 == half);
        let (ct, key) = match again {
            Some(accepted) if time <= accepted.time => {
                self.wallet.contacts_mut().set_due(from, true);
                return Ok(());
            }
            Some(accepted) => (accepted.ct.clone(), contact.key),
            None => {
                let (ct, secret) = encapsulate(kem, &mut rand::make_rng::<rand::rngs::StdRng>())
                    .ok_or(courier::ClientError::Malformed)?;
                let key = contact_key(&half, &public.mailbox(), &commitment, &ct, &secret);
                (ct, Some(SharedKey(key)))
            }
        };
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(from)
            .expect("known contact");
        contact.accepted = Some(Accepted {
            card: Card(card),
            time,
            half: SharedKey(half),
            ct,
        });
        contact.key = key;
        contact.due = true;
        Ok(())
    }

    /// Send every contact that has accepted and is owed an update one: after
    /// a restore from backup, which may predate the last update, after the
    /// courier changed ([`Self::set_contacts_courier`]), and when a contact
    /// accepts the introduction. A send clears its contact's due flag; the
    /// first failure is returned after the rest were tried, and only the
    /// contacts it failed for stay due (a contact whose card names no courier
    /// cannot be sent one: [`Error::NoCourier`]).
    pub async fn send_contact_updates(&mut self) -> Result<(), Error> {
        self.settle().await?;
        let mut failed = None;
        for id in self.wallet.contacts().due() {
            if let Err(e) = self.send_contact_update(id).await {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Send an update to each contact a pull made due: every contact due
    /// now that is not among `tried`, those the send before the pull could
    /// not reach. Best effort, as that send is: a contact it fails for
    /// stays due.
    pub(super) async fn send_updates_made_due(&mut self, tried: &[ContactId]) {
        for id in self.wallet.contacts().due() {
            if !tried.contains(&id) {
                let _ = self.send_contact_update(id).await;
            }
        }
    }

    /// Name `courier` in this wallet's cards for contact `id`, or, without
    /// one, for every contact: the courier the wallet then collects those
    /// addresses at, and tells the contact in a contact update that keeps
    /// the card. Cards given before at another courier are no longer
    /// collected there. With no courier, the cards name none: contacts are to
    /// pay directly and send nothing. Contacts that have not accepted yet are
    /// told when they do. A failure to send an update is not an error: the
    /// contact stays due and is sent it by a later pull.
    pub async fn set_contacts_courier(
        &mut self,
        id: Option<ContactId>,
        courier: Option<String>,
    ) -> Result<(), Error> {
        self.settle().await?;
        if let Some(courier) = &courier {
            check_courier_url(courier)?;
        }
        let contacts = self.wallet.contacts_mut();
        match id {
            Some(id) => {
                contacts
                    .get_mut(id)
                    .ok_or(Error::NoSuchContact(id))?
                    .courier = courier;
                contacts.set_due(id, true);
            }
            None => {
                contacts.set_courier(courier.clone());
                contacts.set_all_due();
                self.network.courier = courier;
            }
        }
        self.persist().await?;
        let _ = self.send_contact_updates().await;
        Ok(())
    }

    /// Give the contact a fresh card and keep its exact update until the
    /// contact acknowledges it. An unsuccessful post leaves the rotation
    /// queued for another pull under the key of the card it replaces.
    pub async fn new_contact_card(&mut self, id: ContactId) -> Result<(), Error> {
        self.settle().await?;
        let contact = self.confirmed(id)?;
        if contact.card.0.courier.is_none() {
            return Err(Error::NoCourier);
        }
        if contact.pending_rotation.is_some() {
            return self.post_rotation(id).await;
        }

        if contact
            .courier
            .as_ref()
            .or(self.wallet.contacts().courier())
            .or(self.network.courier.as_ref())
            .is_none()
        {
            return Err(Error::MissingConfig(
                "a courier is required to receive a card rotation acknowledgement",
            ));
        }
        let previous = contact.my_card();
        let recipient = contact.card.0.opening;
        let courier = contact.courier.clone();
        let shared = *contact.shared().ok_or(Error::ContactUnconfirmed(id))?;
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let card = self.card_at(index, courier.as_ref())?;
        let told = card.courier.clone();
        let sender = Sender {
            key: self.wallet.mailbox_key(previous),
            shared: Some(shared),
        };
        let envelope = seal_message_for(
            self.network.chain.hrp(),
            &recipient,
            Some(&sender),
            &CourierMessage::<P>::ContactUpdate { card, time },
        )
        .ok_or(courier::ClientError::Unsendable)?;

        let before = self.wallet.clone();
        let contact = self.wallet.contacts_mut().get_mut(id).expect("confirmed");
        let mut rotation = PendingRotation {
            previous,
            recipient,
            time,
            envelope,
            couriers: contact.told.iter().cloned().collect(),
        };
        if let Some(courier) = told.as_deref() {
            rotation.keep_courier(courier);
        }
        contact.mine.push(index);
        contact.sent_at = time;
        contact.due = false;
        contact.pending_rotation = Some(rotation);
        self.persist_contact_state(id, before).await?;
        self.post_rotation(id).await
    }

    async fn post_rotation(&mut self, id: ContactId) -> Result<(), Error> {
        self.ensure_rotation_durable(id).await?;
        let contact = self.confirmed(id)?;
        let rotation = contact.pending_rotation.as_ref().expect("pending rotation");
        let courier = contact.card.0.courier.as_deref().ok_or(Error::NoCourier)?;
        // Use the original opening, which the envelope binds. Replaced
        // mailboxes are still collected at the contact's current courier.
        self.courier_client(courier)?
            .post(&rotation.recipient, &rotation.envelope)
            .await?;
        Ok(())
    }

    pub(super) async fn retry_rotations(&mut self) {
        let ids: Vec<_> = self
            .contacts()
            .iter()
            .filter(|contact| contact.pending_rotation.is_some())
            .map(|contact| contact.id)
            .collect();
        for id in ids {
            let _ = self.post_rotation(id).await;
        }
    }

    /// A save error can leave the updated state in memory. Keep it available
    /// for retry, but confirm a successful save before using it over the wire.
    async fn persist_contact_state(
        &mut self,
        id: ContactId,
        before: Wallet<P>,
    ) -> Result<(), Error> {
        let saved = self.persist_or_restore(before).await;
        if saved.is_ok() {
            self.unconfirmed_contact_saves.clear();
            self.unconfirmed_loaded_rotations.clear();
        } else {
            self.unconfirmed_contact_saves.insert(id);
        }
        saved
    }

    async fn ensure_contact_durable(&mut self, id: ContactId) -> Result<(), Error> {
        if self.unconfirmed_contact_saves.contains(&id) {
            self.confirm_contact_saves().await?;
        }
        Ok(())
    }

    /// As [`Self::ensure_contact_durable`], and also for rotation state a
    /// reopened keyfile held: called by the steps that act on that state.
    async fn ensure_rotation_durable(&mut self, id: ContactId) -> Result<(), Error> {
        if self.unconfirmed_contact_saves.contains(&id)
            || self.unconfirmed_loaded_rotations.contains(&id)
        {
            self.confirm_contact_saves().await?;
        }
        Ok(())
    }

    /// One successful save of the whole wallet confirms every contact.
    async fn confirm_contact_saves(&mut self) -> Result<(), Error> {
        self.save_snapshot(&self.wallet.to_keyfile()).await?;
        self.unconfirmed_contact_saves.clear();
        self.unconfirmed_loaded_rotations.clear();
        Ok(())
    }

    /// Apply an incoming update, returning the mailbox to acknowledge when
    /// it rotates an existing contact's card or repeats an applied rotation.
    pub(super) async fn apply_contact_update(
        &mut self,
        from: ContactId,
        card: PaymentRequest,
        time: u64,
    ) -> Result<Option<MailboxId>, Error> {
        let mailbox = card.mailbox();
        let contact = self.contact(from)?;
        if contact.applied_rotation.as_ref().is_some_and(|applied| {
            applied.matches(&card, time) && contact.card.0.mailbox() == mailbox
        }) {
            self.ensure_rotation_durable(from).await?;
            return Ok(Some(mailbox));
        }
        if self.card_refused(&card).is_some()
            || time <= contact.applied_at
            || self
                .wallet
                .contacts()
                .holding(mailbox)
                .is_some_and(|c| c.id != from)
        {
            self.ensure_contact_durable(from).await?;
            return Ok(None);
        }

        let rotation =
            (!contact.pending && contact.card.0.mailbox() != mailbox).then(|| AppliedRotation {
                previous: contact.card.0.opening.key,
                card: Card(card.clone()),
                time,
            });
        let before = self.wallet.clone();
        self.wallet.contacts_mut().apply_update(from, card, time);
        let acknowledge = rotation.is_some();
        if let Some(rotation) = rotation {
            self.wallet
                .contacts_mut()
                .get_mut(from)
                .expect("known contact")
                .applied_rotation = Some(rotation);
        }
        self.persist_contact_state(from, before).await?;
        Ok(acknowledge.then_some(mailbox))
    }

    pub(super) async fn send_rotation_ack(
        &mut self,
        from: ContactId,
        mailbox: MailboxId,
        time: u64,
    ) -> Result<(), Error> {
        self.send_to_contact(
            from,
            &CourierMessage::<P>::CardRotationAck { mailbox, time },
        )
        .await
    }

    /// Finish from an explicitly matching acknowledgement or validated
    /// contact traffic addressed to the new card.
    pub(super) async fn finish_rotation(
        &mut self,
        from: ContactId,
        mailbox: u32,
        acknowledgement: Option<(MailboxId, u64)>,
        courier: &str,
    ) -> Result<(), Error> {
        let contact = self.contact(from)?;
        let Some(rotation) = &contact.pending_rotation else {
            // An acknowledgement of a completed rotation is deleted next:
            // the completion a reopened keyfile held is confirmed first.
            return match acknowledgement {
                Some(_) => self.ensure_rotation_durable(from).await,
                None => self.ensure_contact_durable(from).await,
            };
        };
        if contact.my_card() != mailbox
            || acknowledgement.is_some_and(|(acknowledged, time)| {
                acknowledged != self.wallet.opening_at(mailbox).mailbox() || time != rotation.time
            })
        {
            return Ok(());
        }
        let before = self.wallet.clone();
        let use_ack_route = (contact.sent_at == rotation.time || contact.due)
            && rotation.couriers.iter().any(|route| route == courier);
        let contact = self
            .wallet
            .contacts_mut()
            .get_mut(from)
            .expect("known contact");
        if use_ack_route {
            contact.told = Some(courier.to_owned());
        }
        contact.pending_rotation = None;
        self.persist_contact_state(from, before).await
    }
}
