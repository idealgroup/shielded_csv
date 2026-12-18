//! The wallet's transfer history: one record per payment sent or coin
//! received, persisted with the wallet.

use serde::{Deserialize, Serialize};

use crate::CoinCode;
use crate::contacts::{Card, ContactId};
use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::ledger::StateRoot;
use shielded_csv_core::resource::{
    id::{Address, MailboxOpening},
    value::Value,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sent,
    Received,
}

/// Where a transfer stands. A received coin is `Confirmed` at once: it is
/// credited only against a verified proof (a coin pending its sigil is kept
/// apart, in [`Wallet::incoming`](crate::Wallet::incoming), until then). A
/// sent payment starts `Pending` (the coin is in the pending tree, its
/// finalisation not yet accepted by the publisher), becomes `Published` once
/// the publisher holds the sigil that finalises it, `L2Confirmed` once a
/// publication proof for that sigil verifies under a validator-attested root,
/// and `Confirmed` once the account has ratcheted on that publication. It
/// becomes `Delivered` once its coin is handed over — pending, with the
/// receipt, as soon as the publisher holds the sigil, or as its proof once
/// ratcheted on — to a courier, a file or the platform's download, and stays
/// so through the ratchet. After ratcheting, completed-proof delivery is tracked
/// separately by [`Transfer::proof_delivered`]; a delivered pending handoff does
/// not suppress that delivery. It becomes
/// `DeliveryFailed` when a courier delivery failed; a pending coin's is
/// retried by `deliver_pending`. Completed proofs remain eligible for
/// `deliver_completed` until their delivery succeeds; the browser retries each
/// cycle, and a manual caller can deliver again. [`Transfer::confirmation`] tracks publication
/// progress independently, even while status is `Delivered` or `DeliveryFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    Published,
    Confirmed,
    Delivered,
    DeliveryFailed,
    /// Last, so the other variants keep their persisted encodings.
    L2Confirmed,
}

/// Publication progress, independent of whether the coin was handed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Confirmation {
    Pending,
    Published,
    L2Confirmed,
    Confirmed,
}

/// One transfer. A sent record carries everything `deliver` needs, so
/// the payment can be proven later without the user re-supplying the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    /// Position in the history, stable across reloads.
    pub id: u64,
    pub direction: Direction,
    pub amount: Value,
    /// The payee (sent) or the address of ours the coin was paid to
    /// (received).
    pub counterparty: Address,
    pub coin: [u8; 32],
    /// For a sent payment, the key the finalising sigil exposes — fixed
    /// from the moment the coin is sent, since the key only rotates at the
    /// ratchet — so a ratchet can look the publication up. Payments sent
    /// between two ratchets share one. `None` for a received coin.
    pub nullifier: Option<Nullifier>,
    /// For a received coin, its time ([`Coin::anchor`]): the ledger root
    /// whose block carries the sender's finalising sigil. For a sent
    /// payment, the verified publication root once the wallet ratchets.
    /// The wallet uses this root when locating the block's DA transaction.
    ///
    /// [`Coin::anchor`]: shielded_csv_core::claim::coin::Coin::anchor
    pub anchor: Option<StateRoot>,
    pub status: Status,
    pub confirmation: Confirmation,
    /// A completed proof was handed over, independently of the pending handoff.
    pub proof_delivered: bool,
    /// At least one handoff (pending or completed) was successfully handed over.
    pub handoff_delivered: bool,
    /// Unix seconds, if the platform supplied a clock.
    pub timestamp: Option<u64>,
    /// The DA transaction carrying the sigil (display hex), once a node has
    /// located it: for a sent payment the finalising sigil, at the ratchet or
    /// a later ledger-state update; for a received coin the sender's sigil
    /// at the coin's time, at receipt or a later update, when that block
    /// carries exactly one publication.
    pub txid: Option<String>,
    /// For a sent payment, the courier its proof goes to — the one its
    /// request named, or the payer's choice if it names none. `None` for a
    /// received coin, or a payment whose proof the sender hands over itself.
    /// What delivers on its own: every confirmed payment with one goes there.
    pub courier: Option<String>,
    /// For a sent payment, the courier its payment request named, kept even
    /// when the payer chose a file instead: the default for a `deliver` that
    /// names no destination. Nothing delivers to it on its own.
    pub request_courier: Option<String>,
    /// For a sent payment made to a request, the mailbox opening of the address it
    /// paid, used to seal the handoff through any transport. `None` for a
    /// received coin or a payment made to a bare address by the account API.
    pub recipient_opening: Option<MailboxOpening>,
    /// For a sent payment, the blind index of the payer's card for the payee
    /// whose key authenticates its handoff, telling a contact who paid.
    /// `None`: anonymous, as it always is to a payee that is no contact.
    pub sender_card: Option<u32>,
    /// For a sent payment, the caller's name for what it asked for (a
    /// queued send, say), saved with the payment's coin: a caller that lost
    /// the answer (a tab closed before it noted the send done) and asks
    /// again under the same name is told this payment was made, and nothing
    /// is paid twice ([`crate::service::Error::IntentPaid`]). It goes with
    /// the payment if that is unmade as interrupted.
    pub intent: Option<String>,
    /// For a sent payment, whether the card at `sender_card` is attached to
    /// the handoff, for a payee that is no contact (see
    /// [`Contacts::share_card`](crate::contacts::Contacts::share_card)).
    pub card_shared: bool,
    /// For a received coin, the card the payer attached, once its
    /// authentication under that card's key checked: where to add the payer
    /// as a contact.
    pub payer_card: Option<Card>,
    /// For a sent payment, the contact it went to, as the wallet decided when
    /// it paid: the contact holding the mailbox it paid as a card, current or
    /// earlier, else the one contact that had sent a request to that mailbox
    /// (pending or not), and none when several had
    /// ([`ReceivedRequest::contested`](crate::contacts::ReceivedRequest::contested))
    /// or nobody had. Kept, not looked up again, since anyone can later send
    /// a request naming a mailbox paid before. `None` for a received coin.
    pub payee: Option<ContactId>,
    /// For a sent payment that tipped an X handle, the handle (normalised,
    /// [`crate::names::normalise_handle`]): recorded as the payment is made,
    /// so it stays when the handle's kept bundle is forgotten, its key
    /// changes or its escrow record is dropped.
    pub tip: Option<String>,
    /// For a payment of a tip list, the list's token and what it was paid
    /// for, saved with its coins ([`TipBatch`]).
    pub tip_batch: Option<TipBatch>,
}

/// The tip list a payment belongs to: the list's token, and a digest of the
/// list as it was confirmed and paid (every row's handle, route, the
/// address a direct tip pays and the row's amount, in order). Paying the token again
/// returns the payments only for that very list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TipBatch {
    pub id: [u8; 16],
    pub list: [u8; 32],
}

impl Transfer {
    /// The block-explorer page of the transaction carrying the sigil, under
    /// `explorer` (e.g. `https://mutinynet.com`).
    pub fn explorer_url(&self, explorer: &str) -> Option<String> {
        self.txid
            .as_ref()
            .map(|txid| format!("{}/tx/{txid}", explorer.trim_end_matches('/')))
    }

    /// The handoff code for a sent payment.
    pub fn coin_code(&self) -> CoinCode {
        CoinCode {
            identifier: self.coin,
            recipient: self.counterparty.0,
            amount: self.amount.0,
        }
    }

    /// The ID of the transfer's coin, what a receiver credits it under
    /// ([`shielded_csv_core::claim::coin::Coin::id`]).
    pub(crate) fn coin_id(&self) -> shielded_csv_core::claim::coin::CoinId {
        self.coin_code().coin().id()
    }
}

#[cfg(test)]
mod tests {
    use super::Status;

    #[test]
    fn existing_status_encodings_are_unchanged() {
        assert_eq!(shielded_csv_core::wire::encode(&Status::Pending), vec![0]);
        assert_eq!(shielded_csv_core::wire::encode(&Status::Published), vec![1]);
        assert_eq!(shielded_csv_core::wire::encode(&Status::Confirmed), vec![2]);
        assert_eq!(
            shielded_csv_core::wire::encode(&Status::DeliveryFailed),
            vec![4]
        );
        assert_eq!(
            shielded_csv_core::wire::encode(&Status::L2Confirmed),
            vec![5]
        );
        assert_eq!(
            shielded_csv_core::wire::decode_exact::<Status>(&[2]),
            Some(Status::Confirmed)
        );
    }
}
