//! Contacts and authenticated courier messages (spec: Contact cards, Courier
//! messages): the public card, introductions, contact updates, and requests
//! between contacts. Receiving is [`WalletService::receive`]'s pull, which
//! opens each entry under the keys of the contact its mailbox is kept for.

use super::*;
use crate::contacts::{Card, Contact, SentRequest};

/// An introduction posted to this wallet's public card: a card for the
/// wallet from someone who found its public card, waiting for the user to
/// accept or dismiss it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Introduction {
    /// The sender's card for this wallet, where a reply goes.
    pub card: PaymentRequest,
    /// When the courier took it, in Unix seconds.
    pub posted_at: u64,
    pub(super) mailbox: Address,
    pub(super) courier: String,
    pub(super) entry: Digest,
}

impl WalletService {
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
    fn card_at(&self, index: u32, courier: Option<&String>) -> Result<PaymentRequest, Error> {
        Ok(self.wallet.signed_request(
            self.network.chain,
            index,
            courier
                .or(self.wallet.contacts().courier())
                .or(self.network.courier.as_ref())
                .cloned(),
            None,
            None,
        )?)
    }

    /// The public card: a signed any-amount request on an issued address,
    /// which the first call issues. Others can introduce themselves to it.
    pub async fn public_card(&mut self) -> Result<PaymentRequest, Error> {
        let index = match self.wallet.contacts().public_card() {
            Some(index) => index,
            None => self.issue_public_card().await?,
        };
        self.card_at(index, None)
    }

    /// Move the public card to a fresh address, for instance after spam:
    /// cards shared before go stale, and what is posted to their addresses
    /// is still collected, but its introductions are no longer taken.
    pub async fn rotate_public_card(&mut self) -> Result<PaymentRequest, Error> {
        let index = self.issue_public_card().await?;
        self.introductions.clear();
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
        if card.chain != self.network.chain {
            return Err(Error::WrongNetwork);
        }
        if card.amount.is_some() || card.memo.is_some() {
            return Err(Error::NotACard);
        }
        if self.wallet.index_of(card.address()).is_some() {
            return Err(Error::OwnCard);
        }
        if let Some(contact) = self.wallet.contacts().holding(card.address()) {
            return Err(Error::AlreadyContact(contact.id));
        }
        Ok(())
    }

    /// Add the owner of `card`, their public card, as contact `name`: issue a
    /// fresh address as this wallet's card for them and send an anonymous
    /// introduction carrying it to their public card's mailbox. The contact is
    /// pending until they accept, which their first contact update tells.
    pub async fn add_contact(
        &mut self,
        name: String,
        card: &PaymentRequest,
    ) -> Result<ContactId, Error> {
        self.check_card(card)?;
        let courier = card.courier.as_ref().ok_or(Error::NoCourier)?;
        // The card sent names a courier, or nothing could be sent to it.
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
        let mine = self.card_at(index, None)?;
        let told = mine.courier.clone();
        self.courier_client(courier)?
            .send(
                &card.opening,
                None,
                &CourierMessage::Introduction { card: mine },
            )
            .await?;
        let id = self
            .wallet
            .contacts_mut()
            .add(name, card.clone(), index, true, 0, told);
        self.persist().await?;
        Ok(id)
    }

    /// Accept the introduction from `card`'s address as contact `name`: issue
    /// a fresh address as this wallet's card for them and send them a contact
    /// update carrying it, authenticated under the public card the
    /// introduction was sent to, which they apply as the first update.
    pub async fn accept_introduction(
        &mut self,
        card: Address,
        name: String,
    ) -> Result<ContactId, Error> {
        let introduction = self
            .introductions
            .iter()
            .find(|i| i.card.address() == card)
            .ok_or(Error::NoSuchIntroduction)?
            .clone();
        self.check_card(&introduction.card)?;
        let courier = introduction.card.courier.as_ref().ok_or(Error::NoCourier)?;
        let public = self
            .wallet
            .contacts()
            .public_card()
            .ok_or(Error::NoSuchIntroduction)?;
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let time = self.now().unwrap_or(0).max(1);
        let mine = self.card_at(index, None)?;
        let told = mine.courier.clone();
        let update = CourierMessage::ContactUpdate { card: mine, time };
        self.courier_client(courier)?
            .send(
                &introduction.card.opening,
                Some(&self.wallet.address_key(public)),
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
        self.delete_entry(
            &introduction.courier,
            introduction.mailbox,
            &introduction.entry,
        )
        .await;
        Ok(id)
    }

    /// Dismiss the introduction from `card`'s address: it is deleted from the
    /// courier and not offered again.
    pub async fn dismiss_introduction(&mut self, card: Address) -> Result<(), Error> {
        let at = self
            .introductions
            .iter()
            .position(|i| i.card.address() == card)
            .ok_or(Error::NoSuchIntroduction)?;
        let introduction = self.introductions.remove(at);
        self.delete_entry(
            &introduction.courier,
            introduction.mailbox,
            &introduction.entry,
        )
        .await;
        Ok(())
    }

    /// Delete entry `entry` of the mailbox of this wallet's address
    /// `mailbox` at `courier`, if the wallet can: it is best effort, since a
    /// copy that stays is refused again.
    async fn delete_entry(&self, courier: &str, mailbox: Address, entry: &Digest) {
        let (Some(index), Ok(client)) =
            (self.wallet.index_of(mailbox), self.courier_client(courier))
        else {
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
    async fn send_to_contact(&self, id: ContactId, message: &CourierMessage) -> Result<(), Error> {
        let contact = self.confirmed(id)?;
        let card = &contact.card.0;
        self.courier_client(card.courier.as_ref().ok_or(Error::NoCourier)?)?
            .send(
                &card.opening,
                Some(&self.wallet.address_key(contact.my_card())),
                message,
            )
            .await?;
        Ok(())
    }

    /// Ask contact `id` for `amount` (any amount if `None`): a signed request
    /// on a fresh address naming the courier this wallet's cards for it name,
    /// which counts as one of this wallet's cards for the contact, sent
    /// authenticated. The contact lists it with the contact's name.
    pub async fn send_contact_request(
        &mut self,
        id: ContactId,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        let contact = self.confirmed(id)?;
        if contact.card.0.courier.is_none() {
            return Err(Error::NoCourier);
        }
        let courier = contact.courier.clone();
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let request = self.wallet.signed_request(
            self.network.chain,
            index,
            courier
                .or(self.wallet.contacts().courier().cloned())
                .or(self.network.courier.clone()),
            amount,
            memo,
        )?;
        self.send_to_contact(
            id,
            &CourierMessage::Request {
                request: request.clone(),
            },
        )
        .await?;
        self.wallet
            .contacts_mut()
            .get_mut(id)
            .expect("confirmed")
            .requests
            .push(SentRequest {
                index,
                request: Card(request.clone()),
            });
        self.persist().await?;
        Ok(request)
    }

    /// Take back a request sent to contact `id`, named by its request hash:
    /// the contact is told, and no longer offers to pay it.
    pub async fn cancel_contact_request(
        &mut self,
        id: ContactId,
        request_hash: Digest,
    ) -> Result<(), Error> {
        let sent = self
            .confirmed(id)?
            .requests
            .iter()
            .any(|sent| sent.request.0.request_hash().ok() == Some(request_hash));
        if !sent {
            return Err(Error::NoSuchRequest);
        }
        self.send_to_contact(id, &CourierMessage::Cancel { request_hash })
            .await
    }

    /// Stop offering the request with hash `request_hash` and ignore it if
    /// it is posted again: it is deleted from the courier. A request paid or
    /// seen cancelled is dealt with the same way.
    pub async fn dismiss_request(&mut self, request_hash: Digest) -> Result<(), Error> {
        self.wallet.contacts_mut().tombstone(None, request_hash);
        self.persist().await?;
        self.forget_requests().await;
        Ok(())
    }

    /// Record that `request` was paid: a signed one only, since a bare
    /// address has no hash worth keeping. Saved with the payment.
    pub(super) fn tombstone_paid(&mut self, request: &PaymentRequest) {
        if request.signature.is_some()
            && let Ok(hash) = request.request_hash()
        {
            self.wallet.contacts_mut().tombstone(None, hash);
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
        self.send_to_contact(id, &CourierMessage::ContactUpdate { card, time })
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

    /// Give contact `id` a fresh card, for instance after a key leak: a
    /// fresh address, sent in a contact update authenticated under the card
    /// it replaces, and the card the contact uses from then on.
    pub async fn new_contact_card(&mut self, id: ContactId) -> Result<(), Error> {
        let contact = self.confirmed(id)?;
        let courier = contact.courier.clone();
        let time = self
            .wallet
            .contacts()
            .update_time(id, self.now().unwrap_or(0));
        self.new_address().await?;
        let index = self.wallet.addresses_issued() - 1;
        let card = self.card_at(index, courier.as_ref())?;
        let told = card.courier.clone();
        self.send_to_contact(id, &CourierMessage::ContactUpdate { card, time })
            .await?;
        let contact = self.wallet.contacts_mut().get_mut(id).expect("confirmed");
        contact.mine.push(index);
        contact.sent_at = time;
        contact.told = told;
        self.persist().await
    }
}
