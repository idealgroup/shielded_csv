//! Contacts and authenticated courier messages (spec: Contact cards, Courier
//! messages): the public card, introductions, contact updates, and requests
//! between contacts. Receiving is [`WalletService::receive`]'s pull, which
//! opens each entry under the keys of the contact its mailbox is kept for.

use super::*;
use crate::contacts::{AppliedRotation, Card, Contact, PendingRotation, RequestState, SentRequest};
use crate::message::seal_message_for;

/// An introduction posted to this wallet's public card: a card for the
/// wallet from someone who found its public card, waiting for the user to
/// accept or dismiss it. Every message in it is authenticated under the
/// key of its card: it comes from whoever holds that card, not from anyone
/// known. Introductions from one card are listed as one, with every request
/// they carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Introduction {
    /// The sender's card for this wallet, where a reply goes.
    pub card: PaymentRequest,
    /// When the courier took the first of them, in Unix seconds.
    pub posted_at: u64,
    /// The requests the card's holder asked this wallet to pay, oldest first.
    pub requests: Vec<IntroducedRequest>,
    pub(super) mailbox: MailboxId,
    /// The entries that carried no request (or one already listed), as
    /// courier and entry.
    pub(super) bare: Vec<(String, Digest)>,
}

/// A request that came with an introduction: it becomes a request from the
/// contact when the introduction is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntroducedRequest {
    pub request: PaymentRequest,
    /// When the courier took it, in Unix seconds.
    pub posted_at: u64,
    pub(super) courier: String,
    pub(super) entry: Digest,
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

    /// The introductions waiting for a decision, oldest first: what the last
    /// courier pulls found on the public card, the newest [`REQUESTS_KEPT`]
    /// kept for the session.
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
    /// introductions found on it are dropped; those found on cards given
    /// with payments stay.
    pub async fn rotate_public_card(&mut self) -> Result<PaymentRequest, Error> {
        self.settle().await?;
        let retired = self
            .wallet
            .contacts()
            .public_card()
            .map(|index| self.wallet.opening_at(index).mailbox());
        let index = self.issue_public_card().await?;
        self.introductions.retain(|i| Some(i.mailbox) != retired);
        self.card_at(index, None)
    }

    async fn issue_public_card(&mut self) -> Result<u32, Error> {
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        self.wallet.contacts_mut().set_public_card(index);
        self.persist().await?;
        Ok(index)
    }

    fn check_card(&self, card: &PaymentRequest) -> Result<(), Error> {
        if card
            .check_scope(self.network.chain, self.network.id())
            .is_err()
        {
            return Err(Error::WrongNetwork);
        }
        self.check_request(card)?;
        if !card.card {
            return Err(Error::NotACard);
        }
        if self.wallet.index_of_mailbox(card.mailbox()).is_some() {
            return Err(Error::OwnCard);
        }
        if let Some(contact) = self.wallet.contacts().holding(card.mailbox()) {
            return Err(Error::AlreadyContact(contact.id));
        }
        Ok(())
    }

    /// Add the owner of `card`, their public card, as contact `name`: issue a
    /// fresh address as this wallet's card for them. Nothing is sent: they
    /// can be paid at once, and learn of this wallet when it asks them for a
    /// payment ([`Self::send_contact_request`]). The contact is pending until
    /// they accept, which their first contact update tells.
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
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let told = self.card_at(index, None)?.courier;
        let id = self
            .wallet
            .contacts_mut()
            .add(name, card.clone(), index, true, 0, told);
        self.persist().await?;
        Ok(id)
    }

    /// Accept the introduction from the card with mailbox `card` as contact
    /// `name`: issue
    /// a fresh address as this wallet's card for them and send them a contact
    /// update carrying it, authenticated under the public card the
    /// introduction was sent to, which they apply as the first update.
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
        let courier = introduction.card.courier.as_ref().ok_or(Error::NoCourier)?;
        // Under the key of the card it was sent to: the public card, or one
        // given with a payment.
        let public = self
            .wallet
            .index_of_mailbox(introduction.mailbox)
            .ok_or(Error::NoSuchIntroduction)?;
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let time = self.now().unwrap_or(0).max(1);
        let mine = self.card_at(index, None)?;
        let told = mine.courier.clone();
        let update = CourierMessage::<P>::ContactUpdate { card: mine, time };
        self.courier_client(courier)?
            .send(
                &introduction.card.opening,
                Some(&self.wallet.mailbox_key(public)),
                &update,
            )
            .await?;
        let id = self.wallet.contacts_mut().add(
            name,
            introduction.card.clone(),
            index,
            false,
            time,
            told,
        );
        self.persist().await?;
        self.introductions.retain(|i| i.card != introduction.card);
        // The requests it carried are the contact's now, kept in the
        // mailbox like any request until dealt with.
        let mut gone = introduction.bare.clone();
        for introduced in introduction.requests {
            let hash = introduced.request.request_hash().map_err(Error::Request)?;
            if self.wallet.contacts().is_tombstoned(&hash, id) {
                gone.push((introduced.courier, introduced.entry));
            } else {
                self.wallet.contacts_mut().record_received(
                    hash,
                    introduced.request.mailbox(),
                    id,
                    introduced.request.amount,
                    introduced.request.memo.clone(),
                    introduced.posted_at,
                );
                self.requests.push(Requested {
                    request: introduced.request,
                    posted_at: introduced.posted_at,
                    from: id,
                    mailbox: introduction.mailbox,
                    courier: introduced.courier,
                    entry: introduced.entry,
                });
            }
        }
        self.persist().await?;
        for (courier, entry) in gone {
            self.delete_entry(&courier, introduction.mailbox, &entry)
                .await;
        }
        Ok(id)
    }

    /// Dismiss the introduction from the card with mailbox `card`, with the
    /// requests it carried: they are deleted from the courier and not offered
    /// again.
    pub async fn dismiss_introduction(&mut self, card: MailboxId) -> Result<(), Error> {
        self.settle().await?;
        let at = self
            .introductions
            .iter()
            .position(|i| i.card.mailbox() == card)
            .ok_or(Error::NoSuchIntroduction)?;
        let introduction = self.introductions.remove(at);
        let requests = introduction
            .requests
            .into_iter()
            .map(|r| (r.courier, r.entry));
        for (courier, entry) in introduction.bare.into_iter().chain(requests) {
            self.delete_entry(&courier, introduction.mailbox, &entry)
                .await;
        }
        Ok(())
    }

    /// Delete entry `entry` of this wallet's mailbox `mailbox` at
    /// `courier`, if the wallet can: it is best effort, since a
    /// copy that stays is refused again.
    pub(super) async fn delete_entry(&self, courier: &str, mailbox: MailboxId, entry: &Digest) {
        let (Some(index), Ok(client)) = (
            self.wallet.index_of_mailbox(mailbox),
            self.courier_client(courier),
        ) else {
            return;
        };
        let _ = client.delete(&self.mailbox(index), entry).await;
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
    /// this wallet's current card for it.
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
        self.courier_client(card.courier.as_ref().ok_or(Error::NoCourier)?)?
            .send(
                &card.opening,
                Some(&self.wallet.mailbox_key(contact.my_card())),
                message,
            )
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
            };
            let public = &contact.card.0;
            self.courier_client(public.courier.as_ref().ok_or(Error::NoCourier)?)?
                .send(
                    &public.opening,
                    Some(&self.wallet.mailbox_key(contact.my_card())),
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
    /// it is posted again: it is deleted from the courier, and the contact
    /// that sent it is sent a decline of it. The dismissal stands if the
    /// decline cannot be sent now: it is kept and sent by a later pull
    /// ([`Self::send_declines`]). A request paid or seen cancelled is
    /// dealt with the same way, but declined to no one.
    pub async fn dismiss_request(&mut self, request_hash: Digest) -> Result<(), Error> {
        self.settle().await?;
        let at = self.now().unwrap_or(0);
        let contacts = self.wallet.contacts_mut();
        let open = contacts
            .received()
            .iter()
            .find(|r| r.hash == request_hash && r.state == RequestState::Open)
            .map(|r| r.from);
        contacts.tombstone(None, request_hash);
        contacts.settle_received(&request_hash, None, RequestState::Dismissed, at);
        if let Some(from) = open {
            contacts.queue_decline(from, request_hash);
        }
        self.persist().await?;
        self.forget_requests().await;
        let _ = self.send_declines().await;
        Ok(())
    }

    /// Send every contact the declines it is owed, each cleared by its send;
    /// the first failure is returned after the rest were tried.
    pub async fn send_declines(&mut self) -> Result<(), Error> {
        self.settle().await?;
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

    /// Record that `request` was paid: a signed one only, since a bare
    /// address has no hash worth keeping. Saved with the payment.
    pub(super) fn tombstone_paid(&mut self, request: &PaymentRequest) {
        if request.signature.is_some()
            && let Ok(hash) = request.request_hash()
        {
            let at = self.now().unwrap_or(0);
            let contacts = self.wallet.contacts_mut();
            contacts.tombstone(None, hash);
            contacts.settle_received(&hash, None, RequestState::Paid, at);
        }
    }

    /// Drop the listed requests whose hash is tombstoned, and delete their
    /// entries from the courier.
    pub(super) async fn forget_requests(&mut self) {
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.requests)
            .into_iter()
            .partition(|r| self.wallet.contacts().is_tombstoned(&r.hash(), r.from));
        self.requests = kept;
        for request in gone {
            self.delete_entry(&request.courier, request.mailbox, &request.entry)
                .await;
        }
    }

    /// Drop the listed requests whose hash is tombstoned, as
    /// [`Self::forget_requests`] does, without asking the courier: their
    /// entries are left for the next pull, which finds them tombstoned and
    /// deletes them. For a caller that must not wait on the network.
    pub(super) fn drop_tombstoned_requests(&mut self) {
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.requests)
            .into_iter()
            .partition(|r| self.wallet.contacts().is_tombstoned(&r.hash(), r.from));
        self.requests = kept;
        for request in gone {
            self.seen.remove(&request.entry);
        }
    }

    /// Send contact `id` an update: this wallet's current card for it, and
    /// the time, later than any update sent it before. Authenticated under
    /// that card.
    async fn send_contact_update(&mut self, id: ContactId) -> Result<(), Error> {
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
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let card = self.card_at(index, courier.as_ref())?;
        let told = card.courier.clone();
        let envelope = seal_message_for(
            self.network.chain.hrp(),
            &recipient,
            Some(&self.wallet.mailbox_key(previous)),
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
        if card
            .check_scope(self.network.chain, self.network.id())
            .is_err()
            || !card.card
            || time <= contact.applied_at
            || self.wallet.index_of_mailbox(mailbox).is_some()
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
