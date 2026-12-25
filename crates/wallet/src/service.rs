//! [`WalletService`]: a [`Wallet`] plus the network it talks to, driving the
//! payment flows — create, create a coin, publish, ratchet, update the
//! ledger state, prove a coin, receive —
//! and persisting the wallet through a platform-supplied [`Storage`].
//!
//! The functions follow the spec's payment flow, one relation each:
//! [`WalletService::create_outgoing_coin`] debits the balance offline (Send);
//! [`WalletService::publish`] proves the next key unspent, signs the one
//! sigil over every payment since the last ratchet and submits it (resending
//! a pending one, re-signing a dead one); [`WalletService::ratchet`] takes up
//! its publication (Ratchet); [`WalletService::deliver`] hands a payment's
//! coin proof to a courier, a file or the platform's download; and
//! [`WalletService::receive`] credits proofs pulled from this wallet's
//! courier or handed over by hand (Receive).
//! [`WalletService::update_ledger_state`] catches the account up to the
//! attested tip (Exclude). [`WalletService::pay`] runs the
//! whole sender side for any number of recipients on one sigil.
//! [`WalletService::back_up`] keeps the account's encrypted backup at a
//! courier current, and [`WalletService::restore`] brings it back from the
//! 12 words alone.
//!
//! Each transition runs the spec relation that checks it, and the wallet
//! keeps the account validity proof the relation returns; the recursive
//! proofs themselves are stubs. A frontend polling on a timer calls
//! `ratchet` while a finalisation is pending, then `update_ledger_state`,
//! `deliver` for confirmed payments, and `receive` from its courier,
//! serialised with its other wallet calls.
//!
//! Every method returns what happened as a value; the frontends (CLI, web,
//! iOS) render it. Nothing here prints.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use secp256k1::XOnlyPublicKey;

use crate::archive::ArchiveClient;
use crate::bridge::{self, BridgeClient};
use crate::contacts::{Arrival, Card, Contact, ContactId, RequestId, RequestState, Role};
use crate::courier::{self, CourierClient, Mailbox, SharedClock};
use crate::lightning::{self, AddressTerms, PayoutClient, PayoutTerms};
use crate::message::{
    CourierMessage, DetachedHandoff, open_message_for, verifies_attribution, verifies_carried_card,
    verifies_introduction,
};
use crate::names;
use crate::publisher::{self, PublisherClient, PublisherStatus};
use crate::request::{Chain, PaymentRequest, RequestError, check_amount, is_courier_url};
use crate::rpc;
use crate::storage::{Storage, StorageError};
use crate::transport::SharedTransport;
use crate::validator::{AttestError, ValidatorClient};
use crate::vrpc::VrpcClient;
use crate::wallet::{AccountKeys, PublicationKey};
mod contacts;
mod proofs;
#[cfg(test)]
mod watch_tests;
pub use crate::contacts::{ReceivedRequest, SentRequest};
use crate::withdrawal_tokens::{self, Gate, SignInProvider, TokenClaim};
use crate::{
    CoinCode, Contest, ContestStep, Direction, LightningDestination, LightningPayment,
    LightningState, SentCoin, Status, Transfer, Wallet, WalletError, Withdrawal, WithdrawalOutcome,
};
pub use contacts::{IntroducedRequest, Introduction, RemovedContact};
use glass_core::account::BalanceError;
use glass_core::account::ExcludedPoint;
use glass_core::backup::backup_digest;
use glass_core::claim::coin::{CoinHandoff, PendingCoin};
use glass_core::claim::deposit::GenesisDeposit;
use glass_core::claim::sigil::list::Entry;
use glass_core::claim::sigil::{Nullifier, ReceiptKey, Sigil};
use glass_core::claim::withdrawal::{PolicyError, WithdrawalOpening, verify_acknowledgement};
use glass_core::hash::{Digest, Untagged, ZERO_DIGEST, hash};
use glass_core::ledger::{
    BlockCommitment, LedgerRef, StateRoot,
    accumulator::{AppendOnlyAccumulator, History, HistoryExtension},
};
use glass_core::lightning::parse_lightning_invoice;
use glass_core::parameters::{
    Consensus, ConsensusMismatch, EXCLUSION_TILES, InvalidWindowBounds, NetworkId, ProofSystem,
    Sequencing, check_da_marker,
};
use glass_core::relations::landing::{Landing, next};
use glass_core::relations::prepare::{PrepareStatement, Prepared};
use glass_core::relations::state_transition::deposit::DepositCoin;
use glass_core::relations::{self, AccountProver, Mock};
use glass_core::resource::{
    id::{Address, MailboxId, MailboxOpening, PrivateKey, PublicKey},
    value::Value,
};
use glass_core::transaction::Transaction;
use glass_core::validator::AttestedRoot;
use glass_core::vrpc::{
    CandidateExpiryResponse, InclusionResponse, InclusionStart, RangeNonInclusionResponse,
};
use glass_core::xmss;
use proofs::{Onto, Proofs, Sought, WatchList};

/// The entry and the excluded point the pending prepare proof states.
fn pending_statement<P: AccountProver>(wallet: &Wallet<P>) -> Option<(Entry, ExcludedPoint)> {
    match wallet.pending_prepared()?.statement {
        PrepareStatement::Sigil {
            entry, excluded, ..
        } => Some((entry, excluded)),
        PrepareStatement::Finalised(_) => None,
    }
}

/// A publication found from a requested start, its root attested and
/// chained to that start ([`Proofs::publication`]).
struct LocatedPublication {
    proof: InclusionResponse,
}

/// Whether a sigil can still land ([`Proofs::candidate_expiry`]).
enum CandidateExpiry {
    /// It cannot: its expiry evidence, verified under the attested root.
    Expired(Box<(CandidateExpiryResponse, AttestedRoot)>),
    Unavailable,
}

/// Progress for a delivery pass. Successful transfers are removed; a failed
/// one stays for retry. One payment at a time, its prepared proof survives
/// the failure, so later account changes cannot change the retry; normal
/// grouped delivery keeps only its id
/// ([`WalletService::deliver_grouped_while`]). A normal pass
/// posts the handoffs the batch holds before preparing others. A
/// batch kept across passes resumes where the last stopped
/// ([`Self::carry_over`]): a handoff prepared but not yet uploaded is
/// uploaded without proving again if the wallet still reuses its proof,
/// through the courier route the wallet resolves then, and other payments
/// of its finalisation reuse its proof.
#[derive(Clone)]
pub struct DeliveryBatch<P: AccountProver = Mock> {
    /// Boxed, so a payment held unprepared costs a pointer, not a handoff.
    pending: HashMap<u64, Option<Box<PreparedDelivery<P>>>>,
}

const _: () = assert!(size_of::<Option<Box<PreparedDelivery<Mock>>>>() == size_of::<usize>());

impl<P: AccountProver> Default for DeliveryBatch<P> {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }
}

/// A payment's completed proof, and where and how to post it.
#[derive(Clone)]
struct PreparedDelivery<P: AccountProver> {
    proof: SentCoin<P>,
    route: DeliveryRoute,
    /// Whether an upload of this handoff has started: such a handoff is
    /// retried as it is within a one-at-a-time batch, but not carried over
    /// ([`DeliveryBatch::carry_over`]).
    uploaded: bool,
}

#[derive(Clone)]
struct DeliveryRoute {
    client: CourierClient,
    opening: MailboxOpening,
    sender: Option<PrivateKey>,
    /// The card to attach, for a payee that is no contact.
    card: Option<PaymentRequest>,
    /// The note that goes with the coin ([`Recipient::note`]).
    note: Option<Vec<u8>>,
}

/// How a delivery pass ([`WalletService::deliver_groups`]) orders its
/// batch and what it keeps of a failed upload.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryMode {
    /// Normal delivery in groups of up to 16
    /// ([`WalletService::deliver_grouped_while`]). Handoffs the batch holds
    /// go first, then the rest in the pass's delivery order
    /// ([`WalletService::delivery_order`]), so a batch kept across
    /// passes carries over at most one group. Once a group is recorded,
    /// each of its handoffs whose upload was attempted and that stays in
    /// the batch gives up its payload: its payment stays for retry,
    /// unprepared, so a courier outage holds ids, not proofs. A held
    /// handoff whose payment is not due ([`WalletService::delivery_due`])
    /// gives up its payload the same way when the pass skips it, so
    /// handoffs prepared after it do not take the batch past one group.
    Grouped,
    /// One payment at a time ([`WalletService::deliver_shared_observed`]),
    /// as explicit recovery delivers: payments in the pass's delivery order,
    /// and a failed upload keeps its prepared handoff for the batch's retry.
    OneAtATime,
}

/// The most handoffs one group of grouped delivery
/// ([`WalletService::deliver_grouped_while`]) or of a confirmed batch's
/// worker ([`ConfirmedDeliveries::post_next`]) posts before its outcomes are
/// saved.
const DELIVERY_GROUP: usize = 16;

impl DeliveryMode {
    fn width(self) -> usize {
        match self {
            Self::Grouped => DELIVERY_GROUP,
            Self::OneAtATime => 1,
        }
    }
}

impl<P: AccountProver> PreparedDelivery<P> {
    async fn post(&self) -> Result<courier::Delivered, courier::ClientError> {
        let message = self.message();
        self.route
            .client
            .send(&self.route.opening, self.route.sender.as_ref(), &message)
            .await
    }

    /// The sealed envelope [`Self::post`] posts; sealing is randomised.
    fn seal(&self) -> Result<Vec<u8>, courier::ClientError> {
        self.route.client.seal(
            &self.route.opening,
            self.route.sender.as_ref(),
            &self.message(),
        )
    }

    /// Post `envelope`, as [`Self::seal`] made it.
    async fn post_sealed(
        &self,
        envelope: &[u8],
    ) -> Result<courier::Delivered, courier::ClientError> {
        self.route.client.post(&self.route.opening, envelope).await
    }

    fn message(&self) -> CourierMessage<P> {
        handoff_message(
            CoinHandoff::Coin(Box::new(self.proof.clone())),
            self.route.card.clone(),
            self.route.note.clone(),
        )
    }
}

/// Immutable handoffs from one newly confirmed sigil, all under its one
/// shared proof ([`WalletService::confirmed_delivery_job`]), posted a group
/// at a time ([`Self::post_next`]).
pub struct ConfirmedDeliveries<P: AccountProver> {
    instance: [u8; 16],
    /// Handoffs not yet posted, the one being posted first.
    deliveries: VecDeque<(u64, PreparedDelivery<P>)>,
    /// The completed posts of the group in progress, held here until the
    /// group is returned so that a cancelled [`Self::post_next`] loses none.
    group: Vec<Posted>,
    /// The sealed envelope of the front handoff, kept from its first post
    /// until a post of it completes: a post resumed after a cancelled one
    /// sends the same bytes, which a courier that took them stores once.
    sealed: Option<Vec<u8>>,
}

/// One group's courier results, to record on the originating wallet
/// ([`WalletService::record_courier_outcomes`]).
pub struct DeliveryOutcomes {
    instance: [u8; 16],
    posts: Vec<Posted>,
    /// Whether the courier's refusals have been applied to the wallet's
    /// backoff: once per post, however often the outcomes are recorded.
    refusals_applied: bool,
}

/// One post of [`DeliveryOutcomes`].
struct Posted {
    id: u64,
    result: Result<courier::Delivered, courier::ClientError>,
    /// Whether the payment has been ranked as a failed delivery for this
    /// post ([`WalletService::record_delivery_failure`]): at most once, so
    /// recording the outcomes again does not move it behind later failures.
    ranked: bool,
}

impl DeliveryOutcomes {
    /// The payments the group posted, in order.
    pub fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.posts.iter().map(|post| post.id)
    }

    /// The posts the courier did not take, with its errors.
    pub fn failures(&self) -> impl Iterator<Item = (u64, &courier::ClientError)> {
        self.posts
            .iter()
            .filter_map(|post| post.result.as_ref().err().map(|e| (post.id, e)))
    }
}

impl<P: AccountProver> ConfirmedDeliveries<P> {
    /// Post the next group of up to 16 handoffs, one after another, without
    /// holding a wallet guard; `None` once all have been posted. The caller
    /// records each group's outcomes before posting the next, so a stalled
    /// upload holds back only the acknowledgements of its own group.
    ///
    /// Cancel-safe: the job keeps the group in progress, both the outcomes
    /// of posts that completed and the handoff being posted, until the group
    /// is returned. Called again after a cancelled call, it posts that
    /// handoff again, as the same sealed envelope (the courier stores a
    /// repeated envelope once, and the recipient takes a repeated coin
    /// once), and returns the whole group, the outcomes already completed
    /// included.
    pub async fn post_next(&mut self) -> Option<DeliveryOutcomes> {
        while self.group.len() < DELIVERY_GROUP {
            let Some((id, prepared)) = self.deliveries.front() else {
                break;
            };
            let id = *id;
            let result = match &self.sealed {
                Some(envelope) => prepared.post_sealed(envelope).await,
                None => match prepared.seal() {
                    Ok(envelope) => prepared.post_sealed(self.sealed.insert(envelope)).await,
                    Err(e) => Err(e),
                },
            };
            self.sealed = None;
            self.deliveries.pop_front();
            self.group.push(Posted {
                id,
                result,
                ranked: false,
            });
        }
        (!self.group.is_empty()).then(|| DeliveryOutcomes {
            instance: self.instance,
            posts: std::mem::take(&mut self.group),
            refusals_applied: false,
        })
    }
}

/// The message handing over `handoff`: with its payer's note if it has one
/// ([`Recipient::note`]), else with `card` if one is attached. A payment with
/// a note shares no card ([`WalletService::pay`]), so the two never meet.
fn handoff_message<P: AccountProver>(
    handoff: CoinHandoff<P>,
    card: Option<PaymentRequest>,
    note: Option<Vec<u8>>,
) -> CourierMessage<P> {
    match (note, card) {
        (Some(note), _) => CourierMessage::NotedHandoff { handoff, note },
        (None, Some(card)) => CourierMessage::CardedHandoff {
            handoff,
            card: Box::new(card),
            attribution: Vec::new(),
        },
        (None, None) => CourierMessage::Handoff { handoff },
    }
}

impl<P: AccountProver> DeliveryBatch<P> {
    pub fn new(payments: impl IntoIterator<Item = u64>) -> Self {
        Self {
            pending: payments.into_iter().map(|id| (id, None)).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Make the batch's payments exactly `payments` for its next pass, for a
    /// caller that keeps one batch across passes: a payment no longer listed
    /// is dropped, a new one joins unprepared, and one still listed keeps
    /// its handoff only if it was prepared and no upload of it has started.
    /// A payment whose upload was attempted, whatever came of it, rejoins
    /// unprepared and is proven again: a normal pass releases such a
    /// handoff once its group is recorded, and this drops any still held
    /// (a pass dropped mid-upload). Since a pass posts the handoffs it
    /// holds before preparing others, and releases a held one whose payment
    /// is not due, what is kept is at most the one group a pass prepared and
    /// stopped before uploading: no more handoffs than the pass's group
    /// width. A kept handoff is checked against the wallet,
    /// and its route resolved again, when the next pass reaches it.
    pub fn carry_over(&mut self, payments: impl IntoIterator<Item = u64>) {
        // In place, so a long backlog is not held twice while it is rebuilt.
        let listed: HashSet<u64> = payments.into_iter().collect();
        self.pending.retain(|id, slot| {
            if slot.as_ref().is_some_and(|kept| kept.uploaded) {
                *slot = None;
            }
            listed.contains(id)
        });
        for id in listed {
            self.pending.entry(id).or_insert(None);
        }
        // A backlog that has drained gives its table back; an ordinary
        // batch keeps its capacity for the next pass.
        if self.pending.capacity() > 4 * self.pending.len().max(64) {
            self.pending.shrink_to_fit();
        }
    }

    /// How many of the batch's payments hold a prepared handoff.
    pub fn prepared(&self) -> usize {
        self.pending.values().filter(|slot| slot.is_some()).count()
    }
}

/// The services a wallet talks to. `vrpc`, `validator` and
/// `validator_url` go together: a proof is fetched from the vRPC, or the
/// archive behind it, and the root it verifies under is attested under the
/// pinned `validator` service key: from the signature the serving node
/// relayed with the proof when it has one, else at `validator_url`. Without
/// all three, `publish`, `ratchet`,
/// `pay` and `update_ledger_state` refuse, and `receive` and `coin_proof`
/// work only when no root has to be fetched.
#[derive(Debug, Clone)]
pub struct Network {
    /// Publisher REST endpoint.
    pub publisher: String,
    /// vRPC REST endpoint.
    pub vrpc: Option<String>,
    /// Archive REST endpoint: the full-history proof service, asked for
    /// whatever the vRPC has pruned, cannot be used for, or is out for.
    pub archive: Option<String>,
    /// This wallet's courier: what its payment requests name and where
    /// [`WalletService::receive`] pulls from. Payments are delivered to the
    /// courier of the request they paid, not this one.
    pub courier: Option<String>,
    /// The courier the account's encrypted backup is kept at
    /// ([`WalletService::back_up`]), and restored from by the words alone
    /// ([`WalletService::restore`]): the network's own, which unlike
    /// `courier` the user does not choose. `None` keeps no backup.
    pub backup: Option<String>,
    /// The chain family named by payment request prefixes.
    pub chain: Chain,
    /// The validator's service key (XMSS, `[validator] service_key`): the
    /// only key a signed root is accepted under ([`ValidatorClient`]), and
    /// under validator sequencing what blocks and receipts verify under, the
    /// network's publisher ([`Self::pinned_publisher`]) and part of its
    /// identity ([`Self::id`]).
    pub validator: Option<xmss::PublicKey>,
    /// The permissioned publisher under L1 sequencing, whose receipts are
    /// checked ([`Self::pinned_publisher`]); required there. Under validator
    /// sequencing the validator is the publisher, so this is left unset.
    pub publisher_key: Option<XOnlyPublicKey>,
    /// Validator REST endpoint: the only service that has to hold that
    /// validator's key.
    pub validator_url: Option<String>,
    /// The consensus the wallet runs: always this build's
    /// [`CONSENSUS_VERSION`](glass_core::parameters::CONSENSUS_VERSION), with
    /// the network's maximum anchor age `A` and uniqueness window `B`
    /// ([`Consensus::new`]). The publisher and validator must run the same.
    pub consensus: Consensus,
    /// The network's DA txid marker (hex, as its nodes configure it). The
    /// wallet scans nothing; the marker is here because it is part of the
    /// network's identity ([`Self::id`]).
    pub marker: String,
    /// Use the unbound identity of in-process ledger fixtures.
    pub unbound_for_testing: bool,
    /// The block explorer of the DA chain, e.g. [`MUTINYNET_EXPLORER`], for
    /// [`WalletService::explorer_url`]; `None` links nothing.
    pub explorer: Option<String>,
    /// Where the wallet withdraws: the bridge's REST endpoint. Withdrawal
    /// claims go to it ([`WalletService::withdraw`]), and its status names
    /// the two things the wallet withdraws with
    /// ([`WalletService::bridge_status`]): the bridge's key, which its
    /// acknowledgements are checked against, and the Lightning payout
    /// service ([`WalletService::pay_lightning`]). Neither is pinned here:
    /// the wallet trusts this endpoint's transport for them when it makes a
    /// withdrawal, and keeps what it was told with the withdrawal. `None`
    /// withdraws nothing.
    pub withdraw: Option<String>,
    /// The names service's base URL (`<faucet url>/names`): where X handles
    /// are looked up and tipped ([`WalletService::tip`]); `None` tips no
    /// handle.
    pub names: Option<String>,
}

impl Network {
    /// Refuse a public test service key
    /// ([`glass_core::xmss::PublicKey::is_public_test_key`]) pinned as the
    /// validator on Bitcoin mainnet, where anyone could sign as it.
    pub fn refuse_test_key(&self) -> Result<(), &'static str> {
        match &self.validator {
            Some(key) if self.chain == Chain::Main && key.is_public_test_key() => {
                Err("on Bitcoin mainnet the validator's service key is a public test key")
            }
            _ => Ok(()),
        }
    }

    /// Derive the network identity from the consensus, DA marker and pinned
    /// publishing and sequencing keys. The identity fixes the genesis root
    /// an offline account binds and scopes the validator's signatures.
    pub fn id(&self) -> NetworkId {
        if self.unbound_for_testing {
            NetworkId::unbound()
        } else {
            NetworkId::derive(
                &self.consensus,
                &self.marker,
                self.publisher_key.map(PublicKey).as_ref(),
                self.validator.as_ref(),
            )
        }
    }

    /// The network's one publisher key, resolved from the trusted
    /// configuration: [`Self::publisher_key`] under L1 sequencing, and
    /// [`Self::validator`]'s service key under validator sequencing, where
    /// the validator is the publisher. It is what the network identity
    /// covers, what receipts are checked against, and what the ledger leaves
    /// attribute sigils to. Nothing else in the wallet tells the modes apart
    /// for keys.
    pub fn pinned_publisher(&self) -> Option<ReceiptKey> {
        match self.consensus.sequencing {
            Sequencing::L1 => self.publisher_key.map(|key| ReceiptKey::L1(PublicKey(key))),
            Sequencing::Validator => self.validator.map(ReceiptKey::Validator),
        }
    }

    /// Require the keys the network's identity covers. Every node pins a
    /// publisher, and under validator sequencing a validator, which is also
    /// the publisher, and its identity commits to it
    /// ([`NetworkId::derive`]). A wallet configured without one would derive
    /// the identity of a network no node runs: it could make and save an
    /// account there, and then be refused as another network's once the key
    /// is supplied. So a configured network is refused without them, before
    /// anything is made, opened or stored. So is one under validator
    /// sequencing that sets `publisher_key`, which names no key there, and
    /// one whose DA marker no node could run under (not whole bytes of hex,
    /// or longer than a txid), for the same reason. The unbound identity of
    /// tests needs none of this.
    pub fn require_identity(&self) -> Result<(), Error> {
        if self.unbound_for_testing {
            return Ok(());
        }
        // The marker is hashed as configured, case and all, but it has to be
        // one a node can run: whole bytes of hex, no more of them than a
        // txid has, the rule a node applies at startup. A wallet made under
        // any other marker would be another network's once the marker is
        // corrected.
        if check_da_marker(&self.marker).is_err() {
            return Err(Error::MissingConfig(
                "marker must be the network's DA txid marker: an even number of hex digits, at \
                 most 64, or empty for none",
            ));
        }
        match self.consensus.sequencing {
            Sequencing::L1 if self.publisher_key.is_none() => {
                return Err(Error::MissingConfig(
                    "publisher_key is required under L1 sequencing: the network's identity \
                     covers the publisher its nodes pin ([publisher] pubkey)",
                ));
            }
            Sequencing::L1 => {}
            Sequencing::Validator if self.validator.is_none() => {
                return Err(Error::MissingConfig(
                    "validator is required under validator sequencing: the network's identity \
                     covers the validator that orders its blocks and publishes them \
                     ([validator] service_key)",
                ));
            }
            Sequencing::Validator if self.publisher_key.is_some() => {
                return Err(Error::MissingConfig(
                    "publisher_key is not used under validator sequencing, where the validator's \
                     service key signs receipts as the publisher; leave publisher_key unset",
                ));
            }
            Sequencing::Validator => {}
        }
        Ok(())
    }

    /// Check the signed standing request of a Lightning payout service and
    /// the courier it advertises. A deployment can make the same checks as
    /// [`WalletService::pay_lightning`] before any user opens a wallet.
    pub fn parse_lightning_request(
        &self,
        encoded: &str,
        courier: &str,
    ) -> Result<PaymentRequest, Error> {
        self.require_identity()?;
        self.consensus.check_bounds()?;
        let request = PaymentRequest::parse(encoded, self.chain, self.id())?;
        if self.courier.as_deref() != Some(courier)
            || request.courier.as_deref() != Some(courier)
            || request.amount.is_some()
        {
            return Err(Error::Lightning(
                "the Lightning payout service takes payments through another courier than this wallet's".into(),
            ));
        }
        // The coin is bound to its payout instructions only where the
        // service's request carries its identity, and a service takes only
        // a coin so bound as a payout: one paid to a request without it
        // would only come back.
        if request.identity.is_none() {
            return Err(Error::Lightning(
                "the Lightning payout service's request does not bind a coin to its payout instructions".into(),
            ));
        }
        Ok(request)
    }

    /// Require `wallet` to have been made on this network. A keyfile or a
    /// backup can be from a different network. Opened here it would
    /// issue addresses and take payments it can never spend, since no root
    /// of this network extends its own. Check the wallet's proof window
    /// against configured consensus before accepting its saved state.
    ///
    /// Settings no network runs under say nothing of the wallet: missing
    /// keys or windows out of bounds are the settings' own error, never
    /// [`Error::OtherNetwork`]. Their identity is no network's, so every
    /// wallet would differ from it, and a wallet that opens once the
    /// settings are corrected would be offered for removal as another
    /// network's.
    pub fn check<P: AccountProver>(&self, wallet: &Wallet<P>) -> Result<(), Error> {
        self.require_identity()?;
        self.consensus.check_bounds()?;
        let (made_on, configured) = (wallet.network(), self.id());
        if made_on != configured {
            return Err(Error::OtherNetwork {
                wallet: made_on,
                configured,
            });
        }
        if wallet.uniqueness_window() != self.consensus.uniqueness_window {
            return Err(Error::InvalidProof(
                "wallet proof uses a different consensus uniqueness window",
            ));
        }
        Ok(())
    }

    /// The ledger the network starts from, whose root no other network
    /// has: what an account made offline binds.
    pub fn genesis(&self) -> LedgerRef {
        LedgerRef::genesis_of(&self.id())
    }
}

/// The Mutinynet block explorer, for [`Network::explorer`].
pub const MUTINYNET_EXPLORER: &str = "https://mutinynet.com";

/// Which service served a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Vrpc,
    Archive,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Source::Vrpc => "vRPC",
            Source::Archive => "archive",
        })
    }
}

/// How a freshly created wallet bound its ID to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// Bound to a verified vRPC root — the ledger's genesis root when the
    /// ledger is empty.
    Root { root: StateRoot },
    /// Bound to the genesis root without asking a node. `reason` says why a
    /// configured vRPC was not used; `None` when none was configured.
    Offline { reason: Option<String> },
}

/// A wallet just created.
#[derive(Debug, Clone)]
pub struct Created {
    pub address: Address,
    pub identity: Digest,
    pub binding: Binding,
    /// The 12 backup words.
    pub mnemonic: Option<bip39::Mnemonic>,
}

/// How the trusted ledger state moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerStateAdvance {
    /// The root was already the one held.
    Unchanged,
    /// Moved onto `to`, proven an append-only extension of the held root by
    /// a consistency proof `via` served.
    Advanced { to: StateRoot, via: Source },
}

/// What a state is signed again over once its stale sigil is proven dead
/// ([`WalletService::abandon_dead_finalisation`]).
struct Replacement<P: AccountProver> {
    checks: Checks,
    /// The wallet as it was, with the dead sigil signed.
    signed: Wallet<P>,
}

/// The uniqueness evidence gathered before signing a finalisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checks {
    /// The wallet caught up onto the root the range reaches, by Exclude
    /// steps, so the sigil anchors where its exclusion evidence ends.
    pub ledger_state: LedgerStateAdvance,
    /// The serving node's last ingested height.
    pub tip_height: Option<u32>,
    /// Blocks tiled from the account's anchor to the signed root: the next
    /// nullifier was absent from every one.
    pub tiles: usize,
    pub via: Source,
}

/// A payment sent: the coin is in the pending tree, awaiting finalisation.
#[derive(Debug, Clone)]
pub struct Sent {
    /// The sender's handle on the coin, for [`WalletService::coin_proof`]
    /// once the payment is ratcheted on. Not a handoff: a receiver credits
    /// nothing from it.
    pub code: CoinCode,
    /// The key the finalising sigil will expose.
    pub nullifier: Nullifier,
    pub balance: Value,
}

/// The account finalised: one sigil over every pending payment, held by the
/// publisher.
#[derive(Debug, Clone)]
pub struct Finalised {
    pub nullifier: Nullifier,
    pub balance: Value,
    /// `None` when no vRPC was configured and the sigil went out unchecked,
    /// or when a sigil signed earlier was resent.
    pub checks: Option<Checks>,
    /// A sigil signed by an earlier attempt was resent unchanged.
    pub resubmitted: bool,
    /// The publisher answered `409 in-ledger` and the publication proof
    /// shows this very sigil: a prior attempt whose response was lost has
    /// landed.
    pub already_published: bool,
    /// An earlier sigil had gone stale and was proven dead and replaced.
    pub resigned: bool,
}

/// How a payment's handoff reaches its recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// Post it to this courier: the mailbox the payee pulls from.
    Courier(String),
    /// Write it to this file, for a manual handoff.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
    /// Hand it back for the platform to download or share — a browser or
    /// phone app with no file of its own to write.
    FileDownload,
    /// Publish now and let the platform prepare and share the handoff later.
    Manual,
}

/// A coin handed over: its proof, or the coin pending its sigil's
/// publication, which the payee completes.
#[derive(Debug, Clone)]
pub enum Delivered {
    /// The courier holds it.
    Courier,
    /// Written to this file.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
    /// A recipient-sealed handoff, for the platform to download or share.
    Download(DetachedHandoff),
}

/// Where [`WalletService::receive`] takes coin proofs from.
#[derive(Debug, Clone)]
pub enum Origin<P: AccountProver = Mock> {
    /// Every issued address's mailbox on this wallet's own courier.
    Courier,
    /// Verified as usual, with transport and confidentiality handled by the caller.
    Handoff(Handoff<P>),
    /// A recipient-sealed handoff the sender gave by hand.
    Direct(DetachedHandoff),
    /// A file holding a recipient-sealed handoff.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
}

/// What a [`WalletService::receive`] credited.
#[derive(Debug, Default, Clone)]
pub struct Receipts {
    pub received: Vec<Received>,
    /// Coins handed over pending their sigil's publication, kept to be
    /// credited once it lands ([`WalletService::incoming`]).
    pub pending: usize,
    /// Courier entries that failed for a reason of their own, and pending
    /// coins whose sigil can no longer land or whose proof was refused; the
    /// entries are not fetched again this session.
    pub rejected: usize,
    /// Courier entries whose anchor or coin time no configured proof service
    /// can chain yet; tried again on the next pull.
    pub deferred: usize,
    /// Couriers whose mailboxes could not be listed or fetched from; the
    /// others were pulled.
    pub unreachable: Vec<String>,
    /// Couriers whose pull stopped before their last mailbox and is
    /// continued by the next pull ([`WalletService::receive`]): a listing
    /// that stopped partway, for any reason, after some mailboxes were
    /// listed, or one refused for the rate limit (`429`) before any was; or
    /// a fetch refused for the rate limit. Not named in `unreachable` too.
    pub partial: Vec<PartialPull>,
    /// The couriers this pull pulled: every courier collected at, or, for a
    /// pull going on with unfinished couriers, those only. A courier not
    /// named here was not checked by this pull, whatever an earlier one
    /// found there.
    pub pulled: Vec<String>,
}

/// A courier whose pull stopped before its last mailbox
/// ([`Receipts::partial`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialPull {
    /// The courier's URL.
    pub courier: String,
    /// How many of its mailboxes this pull listed and worked through, from
    /// where the pull before stopped: none for a courier that refused the
    /// first listing, or a first fetch, for the rate limit. A caller pulling
    /// again sees from this, and from `fetched`, whether the courier is
    /// still letting the pulls move on.
    pub listed: usize,
    /// How many of its entries this pull fetched. A pull that stopped
    /// within a mailbox still got further than the one before if it
    /// fetched any: it goes on from the entry refused, past the entries
    /// before it, deferred ones included, that credit nothing.
    pub fetched: usize,
}

/// Where a courier's unfinished scan of its mailboxes goes on
/// ([`WalletService::list_resume`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ListResume {
    /// The blind index of the mailbox it goes on at.
    index: u32,
    /// The id of that mailbox's entry whose fetch was refused, for a scan
    /// stopped within it: the entries listed before it were taken or
    /// deferred by this scan and are skipped. If it is no longer listed
    /// (deleted or expired since), the mailbox is scanned from its first
    /// entry: a listed time would not do, since the courier times a new
    /// entry from the entries still present, and one posted after another
    /// copy of the wallet deleted the newest could be listed before the
    /// refused one. `None` goes on at the mailbox's first entry.
    at: Option<Digest>,
}

/// One payee of [`WalletService::pay`].
#[derive(Debug, Clone)]
pub struct Recipient {
    /// The signed payment request from the recipient.
    pub to: PaymentRequest,
    /// Required when `to` names no amount; must equal it when it does
    /// ([`PaymentRequest::amount_to_pay`]).
    pub amount: Option<Value>,
    /// Where the proof goes. `None` is the courier `to` names; a different
    /// courier is refused, since the payee pulls only from its own.
    pub destination: Option<Destination>,
    /// Whether to tell the payee, if it is a contact, who paid: its handoff
    /// is then authenticated under the card this wallet gave it. Anonymous
    /// otherwise.
    pub tell_sender: bool,
    /// The caller's name for this payment (a queued send, say), kept with
    /// it in history ([`crate::history::Transfer::intent`]). A `pay` naming
    /// an intent already paid is refused, and pays nothing
    /// ([`Error::IntentPaid`]). At most
    /// [`crate::wallet::INTENT_ID_BYTES`] bytes, and named once per `pay`.
    pub intent: Option<String>,
    /// Whether to attach a card of this wallet's for a payee that is no
    /// accepted contact, so that they can add this wallet as a contact.
    /// `None` is the wallet's setting ([`WalletService::share_card`]).
    pub attach_card: Option<bool>,
    /// What the payer reviewed this payment to disclose, which `pay`
    /// carries out exactly or refuses ([`Disclosure`]); it then stands in
    /// for `tell_sender` and `attach_card`. `None` (the CLI's) asks for no
    /// check: those two decide.
    pub expect: Option<Disclosure>,
    /// Refuse the payment if `to`'s signed request is one this wallet has
    /// recorded as paid or dismissed, or is repeated in this `pay`
    /// ([`Error::RequestAlreadySettled`]): a request paid from where it was
    /// listed as open, which another tab may have paid since.
    pub require_unpaid: bool,
    /// Where `to` was listed as open, for a request paid from that listing:
    /// `pay` refuses it ([`Error::RequestAlreadySettled`]) unless that very
    /// listing still holds it open, so a contact's cancellation or a
    /// dismissed introduction since is not paid from a row that still shows
    /// it. `None` checks no listing.
    pub listed: Option<Listed>,
    /// A note for the payee, sealed with the coin in every handoff of it
    /// ([`crate::message::CourierMessage::NotedHandoff`]) and kept with the
    /// coin on both sides ([`crate::Wallet::note`]): what a service paid this
    /// way needs to know about the payment. At most
    /// [`crate::message::MAX_NOTE_BYTES`]; it goes only in an anonymous
    /// handoff through a courier with no card, so a payment that would tell
    /// its sender or carry a card (`tell_sender`, `attach_card`, `expect`)
    /// is refused ([`Error::InvalidNote`]), and a noted coin is never handed
    /// over as a file, which carries no note.
    pub note: Option<Vec<u8>>,
}

/// Where a request paid from a listing was listed ([`Recipient::listed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    /// A request a contact sent this wallet, by its record
    /// ([`WalletService::received_requests`]): still open, neither paid,
    /// dismissed, nor cancelled by the contact.
    Received(RequestId),
    /// A request an introduction from the card with mailbox `card`
    /// carried, by its hash: that introduction still waiting, and still
    /// carrying it.
    Introduced { card: MailboxId, hash: Digest },
}

/// What a payer reviewed a payment to disclose: whom it tells who paid, and
/// whether it carries this wallet's card. `pay` decides both again under
/// its lock, before any coin or card is made, and refuses the whole
/// payment ([`Error::DisclosureChanged`]) where the wallet can no longer do
/// what was reviewed: a contact to tell that the wallet would not tell
/// now ([`WalletService::attribution`] names another or nobody), or a card
/// where none can go now ([`WalletService::can_attach_card`]: another tab
/// accepted the payee, say). It never discloses more than was reviewed: an
/// anonymous payment is anonymous, and one reviewed without a card carries
/// none, whatever the sharing setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disclosure {
    /// The contact told who paid, as `attribution` named it when reviewed
    /// with Tell on; `None` pays anonymously.
    pub tell: Option<ContactId>,
    /// Whether the payment carries a card of this wallet's.
    pub attach_card: bool,
}

/// How a request of this wallet's own stands
/// ([`WalletService::request_status`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestStatus {
    /// What the confirmed payments at its address brought, together.
    pub received: Value,
    /// Those payments: their history ids and amounts, oldest first.
    pub payments: Vec<(u64, Value)>,
    /// What coins handed over to its address, pending their sigil, would
    /// bring: announced, not yet received.
    pub pending: Value,
    pub state: RequestPaid,
}

/// Whether a request of this wallet's own is answered, by confirmed
/// payments alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPaid {
    /// Nothing received.
    Open,
    /// Less than its amount received.
    PartlyPaid,
    /// Its amount received, or anything for a request of any amount.
    Paid,
}

/// What a [`WalletService::pay`] did.
#[derive(Debug)]
pub struct Paid {
    /// The new payments' history ids, in recipient order.
    pub ids: Vec<u64>,
    pub published: Finalised,
    /// `None` when the sigil had not landed by the timeout (always, for a
    /// zero timeout): the payments are published, handed over and saved, and
    /// [`WalletService::ratchet`] finishes the account's own side later.
    pub ratcheted: Option<Ratcheted>,
    /// Every delivery tried, by payment id: the new payments' pending coins,
    /// handed over as soon as the receipt was held, and the proofs of an
    /// earlier finalisation this call ratcheted on first whose coins had not
    /// been handed over.
    pub deliveries: Vec<(u64, Result<Delivered, Error>)>,
}

/// Where a publication proof came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Publication {
    pub via: Source,
    /// The block the sigil landed in.
    pub height: u32,
    /// The serving node's last ingested height.
    pub tip_height: Option<u32>,
}

impl std::fmt::Display for Publication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tip = self.tip_height.map_or("none".into(), |h| h.to_string());
        match self.via {
            Source::Vrpc => write!(f, "vRPC retained block {}, tip {tip}", self.height),
            Source::Archive => write!(f, "archive full history, tip {tip}"),
        }
    }
}

/// What a [`WalletService::ratchet`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RatchetOutcome {
    /// The sigil landed and the account ratcheted on it.
    Landed(Ratcheted),
    /// The sigil had not landed and could no longer: it was proven dead and
    /// the same state signed again, at a newer anchor, and submitted
    /// ([`WalletService::ratchet`]). The new sigil, under the same key, is
    /// the one now pending.
    Replaced { nullifier: Nullifier },
    /// The sigil is not on the ledger yet. It can still land in this many
    /// more blocks; at zero its anchor has gone stale and the next
    /// [`WalletService::publish`] proves it dead and signs again.
    NotLanded { blocks_until_stale: u64 },
}

/// The account ratcheted on its last publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ratcheted {
    pub nullifier: Nullifier,
    pub publication: Publication,
    /// The root the account is now anchored at: the coins' time.
    pub anchored_at: StateRoot,
    /// The payments the publication finalised: their proofs are ready for
    /// [`WalletService::deliver`].
    pub confirmed: Vec<Transfer>,
}

/// A withdrawal made ([`WalletService::withdraw`]).
#[derive(Debug, Clone)]
pub struct Withdrawn {
    /// The payment's history id.
    pub id: u64,
    /// The withdrawal key: what the bridge records the payout under, and
    /// what its L1 payout would carry.
    pub key: Digest,
    /// The output script withdrawn to.
    pub script: Vec<u8>,
    pub published: Finalised,
    /// The bridge's acknowledgement, when the claim reached it: as the
    /// pending coin as soon as the receipt was held, else as the proof once
    /// ratcheted. `None` if an ordinary bridge request failed (see
    /// `claim_error`), or neither was to hand by the timeout;
    /// `claim_withdrawal` finishes it.
    pub acknowledged: Option<bridge::Acknowledged>,
    /// The last ordinary bridge failure, if the claim still needs retrying.
    /// The coin has already been created and published; retry the existing
    /// withdrawal with `claim_withdrawal`, never repeat `withdraw`.
    pub claim_error: Option<String>,
    /// Whether that failure was the bridge refusing the claim for its
    /// withdrawal token ([`bridge::ClientError::Token`]): the retry needs
    /// another token, with `claim_withdrawal_with`.
    pub claim_token_refused: bool,
    /// `None` when the sigil had not landed by the timeout.
    pub ratcheted: Option<Ratcheted>,
}

/// A coin proof assembled.
#[derive(Debug, Clone)]
pub struct Proven<P: AccountProver = Mock> {
    pub proof: SentCoin<P>,
}

/// A coin credited.
#[derive(Debug, Clone)]
pub struct Received {
    /// The contact whose card key authenticated the coin's handoff, as the
    /// wallet keeps it ([`Contacts::payer`](crate::contacts::Contacts::payer)):
    /// also for a coin kept pending and credited later.
    pub from: Option<ContactId>,
    pub amount: Value,
    pub balance: Value,
    /// How this wallet's ledger state moved to attest the sender's anchor.
    pub ledger_state: LedgerStateAdvance,
    pub transfer: Transfer,
}

/// What changed, for a frontend to react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    BalanceUpdate(Value),
    /// A payment's finalisation is ratcheted on: its proof is ready for
    /// [`WalletService::deliver`].
    PaymentConfirmed(Transfer),
    CoinReceived(Transfer),
    /// First successfully persisted handoff, pending or completed, once per payment.
    PaymentDelivered(Transfer),
    LedgerStateUpdated(LedgerStateAdvance),
}

/// A subscriber to [`Event`]s.
#[cfg(not(target_arch = "wasm32"))]
pub type Listener = Box<dyn Fn(&Event) + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type Listener = Box<dyn Fn(&Event)>;

/// Told of each coin received, by its seed ([`Transfer::coin`]), once it
/// is verified and before the wallet first saves it
/// ([`WalletService::before_receipt_saved`]).
#[cfg(not(target_arch = "wasm32"))]
pub type ReceiptHook = Box<dyn Fn(&[u8; 32]) -> Result<(), StorageError> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type ReceiptHook = Box<dyn Fn(&[u8; 32]) -> Result<(), StorageError>>;

/// Unix seconds now, from the platform.
#[cfg(not(target_arch = "wasm32"))]
pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type Clock = Box<dyn Fn() -> u64>;

/// What a sender handed a recipient.
#[derive(Debug, Clone)]
pub enum Handoff<P: AccountProver = Mock> {
    /// The whole coin proof, verifiable offline. Boxed: a proof carries whole
    /// Merkle paths and dwarfs a bare code.
    Proof(Box<SentCoin<P>>),
    /// The coin pending its sigil's publication, with the prepare proof, the
    /// sigil and the receipt: kept and completed once the sigil lands.
    Pending(Box<PendingCoin<P>>),
    /// Just the coin. Not enough to credit: only the sender's account can
    /// prove it.
    Code(CoinCode),
}

impl<P: AccountProver> std::str::FromStr for Handoff<P> {
    type Err = WalletError;

    /// The encodings are disjoint: the two handoffs share a tagged encoding
    /// ([`CoinHandoff`]), and either carries the code plus evidence, so a
    /// code always runs out of bytes as a handoff, and a handoff always
    /// leaves trailing bytes as a code.
    fn from_str(s: &str) -> Result<Self, WalletError> {
        let s = s.trim();
        match s.parse::<CoinHandoff<P>>() {
            Ok(CoinHandoff::Coin(proof)) => return Ok(Handoff::Proof(proof)),
            Ok(CoinHandoff::Pending(pending)) => return Ok(Handoff::Pending(pending)),
            Err(_) => {}
        }
        s.parse::<CoinCode>().map(Handoff::Code)
    }
}

/// Errors from the wallet service.
#[derive(Debug)]
pub enum Error {
    Storage(StorageError),
    Rpc(rpc::ClientError),
    Publisher(publisher::ClientError),
    Courier(courier::ClientError),
    Bridge(bridge::ClientError),
    /// The Lightning payout service refused or failed.
    Payout(lightning::ClientError),
    /// The script or amount fails the bridge's withdrawal policy: a coin to
    /// it would be spent and unpayable, so none is made.
    Policy(PolicyError),
    /// The Lightning destination, amount or payout terms are unsuitable
    /// before spending.
    Lightning(String),
    /// The wallet has already withdrawn to this script, in the withdrawal
    /// with history id `payment`. A payout is public on L1, so two payouts
    /// to one script are linked there. Raised before any coin is made;
    /// [`WalletService::withdraw_reusing_script`] is the explicit override.
    WithdrawalScriptReused {
        payment: u64,
    },
    /// The bridge's acknowledgement does not verify under the bridge key
    /// kept with the withdrawal ([`Withdrawal::bridge_key`]).
    BadAcknowledgement,
    /// The bridge admits a new coin only with a withdrawal token
    /// ([`crate::withdrawal_tokens`]), and none was given. Raised before any
    /// coin is made.
    TokenRequired,
    /// The bridge's withdrawal tokens could not be requested or finished.
    Tokens(crate::withdrawal_tokens::Error),
    /// The bridge said it would not admit a coin with the withdrawal token
    /// given, with its reason. Raised before any coin is made.
    TokenRefused(String),
    /// New withdrawals are not taken today: the bridge's or the Lightning
    /// payout service's withdrawal window has not opened or has closed.
    /// Raised before any coin is made.
    WithdrawalsShut(glass_core::claim::withdrawal::WindowShut),
    /// The bridge answered with another claim's key.
    WrongClaim,
    /// The reported payout does not match the withdrawal's key, script or value.
    WrongPayout,
    /// An error after a payment's coins were saved and could no longer be
    /// unmade: the payments `ids` are in this wallet, signed or to be signed
    /// by its next sigil, and paying again would pay twice.
    PaymentAfterSpend {
        ids: Vec<u64>,
        cause: Box<Error>,
    },
    /// Local storage could not confirm the outcome of a payment.
    PaymentOutcomeUncertain,
    /// A `pay` was refused, and made nothing, because payments were already
    /// made under some of the intents its recipients name
    /// ([`Recipient::intent`]): those `intents`, and the payments `ids` made
    /// under them. The other recipients were not paid either.
    IntentPaid {
        intents: Vec<String>,
        ids: Vec<u64>,
    },
    /// A payment intent was empty, too long
    /// ([`crate::wallet::INTENT_ID_BYTES`]), or named twice in one `pay`.
    InvalidIntent,
    /// A note was longer than [`crate::message::MAX_NOTE_BYTES`], asked
    /// for with a payment that would tell its sender or carry a card
    /// (`tell_sender`, `attach_card`, or the reviewed [`Disclosure`] that
    /// stands in for them), or with a payment handed over other than
    /// through a courier: a file handoff carries no note.
    InvalidNote,
    /// A Lightning payment was asked for under an intent an earlier one of
    /// other terms (destination, amount, an address's metadata) was made or
    /// recorded under: nothing is paid ([`WalletService::pay_lightning`]).
    IntentConflict {
        intent: String,
    },
    /// A `pay` or `withdraw` was refused, and made nothing, because an
    /// earlier one never returned (the process was killed, a browser tab
    /// closed) after its sigil was signed: the payments `ids` were made then
    /// and stand. Told once; the next `pay` or `withdraw` goes ahead.
    PaymentInterrupted {
        ids: Vec<u64>,
    },
    /// An error after a withdrawal was persisted; retains its recovery handle.
    WithdrawalAfterSpend {
        id: u64,
        key: Digest,
        cause: Box<Error>,
    },
    Request(RequestError),
    Wallet(WalletError),
    Balance(BalanceError),
    /// The network's maximum anchor age and uniqueness window are not
    /// `1 <= A <= B`.
    WindowBounds(InvalidWindowBounds),
    /// No keyfile in storage.
    NoWallet(String),
    /// The backup courier holds no backup for these words.
    NoBackup,
    /// The backup the courier holds is not an older state of this account:
    /// another copy of the wallet has moved on, or it is another account of
    /// the same words. It is left in place.
    BackupConflict,
    /// The backup is larger than the courier keeps (`413`).
    BackupTooLarge,
    /// The backup at the courier is an earlier state of this wallet holding
    /// a pending coin sent with a note that this wallet has no room to take
    /// over yet ([`WalletService::back_up`]): it is left in place until the
    /// coins this wallet has pending land or are dropped.
    BackupAwaitsIncoming,
    /// A keyfile is already in storage.
    WalletExists(String),
    AddressNotIssued {
        index: u32,
        issued: u32,
    },
    /// A request to sign again is for an address that is not this wallet's.
    NotOurAddress,
    /// The operation needs services the [`Network`] does not configure.
    MissingConfig(&'static str),
    /// The validator's answer is not the pinned key's signature over the
    /// root asked about.
    UntrustedRoot,
    /// `validator_url` does not serve the validator API.
    NotAValidator,
    /// `validator_url` is a validator, but not the pinned one.
    WrongValidator {
        served: String,
    },
    /// The validator has not had the root a proof verifies under: it is
    /// behind the node that served the proof, or that node's root is not
    /// the ledger's. Nothing was relied on; the operation can be retried.
    Unattested,
    /// A pending handoff's receipt failed the network's pinned receipt key.
    PendingReceiptRejected,
    /// A proof failed verification.
    InvalidProof(&'static str),
    /// The vRPC has pruned what the operation needs and no archive is
    /// configured, or the archive could not serve it either.
    Pruned(&'static str),
    /// The publisher has not yet scanned the block the sigil's anchor
    /// names; the finalisation stays pending and is resent later.
    PublisherBehind,
    /// The publisher has too many bundles queued for the sigil's anchor to
    /// stay admissible; the finalisation stays pending and is resent later.
    PublisherBacklogged,
    /// The publisher holds a different sigil under this account's key.
    PublisherConflict,
    /// The ledger holds a different sigil under this account's key: another
    /// copy of the wallet published first. The pending sigil can never land.
    SpentByAnotherCopy,
    /// The ledger already holds a sigil under the key this wallet would
    /// sign with next: the wallet is an older state of its account than one
    /// that published, as a wallet restored from a backup made before its
    /// last sigil is. It can sign nothing.
    StaleWallet,
    /// The publisher, validator, vRPC or archive runs another consensus than
    /// the [`Network`]'s.
    OtherConsensus(Box<ConsensusMismatch>),
    /// The stored wallet was made on another network than the one
    /// configured: another consensus, marker or pinned key.
    /// Its account is bound to that network's history and is not opened.
    OtherNetwork {
        wallet: NetworkId,
        configured: NetworkId,
    },
    /// The finalisation's sigil is not on the ledger (yet).
    NotOnLedger,
    /// No finalisation awaits its ratchet.
    NothingPending,
    /// No sent payment with this id.
    NoSuchPayment(u64),
    /// Courier results captured from a different wallet instance.
    ForeignDelivery,
    /// A bare coin code was handed over where only a coin proof credits.
    NeedsProof,
    /// The detached handoff cannot be read or opened by this wallet.
    BadHandoff,
    /// A payee has no courier and no destination was given for its proof.
    NoDestination,
    /// A contact's request names no courier to send a request through.
    NoCourier,
    /// No contact with this id.
    NoSuchContact(ContactId),
    /// The contact was not removed: an open request sent to it could not be
    /// cancelled first, for `cause`.
    ContactNotRemoved {
        id: ContactId,
        cause: Box<Error>,
    },
    /// The contact has not accepted this wallet's introduction yet, so only
    /// its public card is known, which takes introductions alone.
    ContactPending(ContactId),
    /// The card is already the contact's.
    AlreadyContact(ContactId),
    /// The card is an address of this wallet's own.
    OwnCard,
    /// What a payment would disclose is no longer what its payer reviewed
    /// ([`Recipient::expect`]), for the recipient at `index`: nothing was
    /// made.
    DisclosureChanged {
        index: usize,
    },
    /// The recipient at `index` was to carry this wallet's card, and its
    /// coin is handed over by file ([`Destination::Manual`] or
    /// [`Destination::FileDownload`]), which carries no card: nothing was
    /// made.
    CardNeedsCourier {
        index: usize,
    },
    /// A payment of a request listed as open ([`Recipient::require_unpaid`])
    /// would pay one this wallet recorded as paid or dismissed, or one named
    /// twice: nothing was made.
    RequestAlreadySettled,
    /// The request is not marked as a contact card: a request to pay is not one.
    NotACard,
    /// No introduction from this card is waiting.
    NoSuchIntroduction,
    /// This wallet has sent the contact no request with this hash.
    NoSuchRequest,
    /// The card is for another network.
    WrongNetwork,
    /// The payment made no request, so the mailbox opening of the address it paid,
    /// which a post to a courier carries, is not known.
    NoOpening(u64),
    /// A courier other than the one the payee's request names.
    CourierMismatch {
        requested: String,
        given: String,
    },
    /// A handoff file could not be read or written.
    Io(std::io::Error),
    /// A gift secret that is not 32 hex digits.
    BadGift,
    /// The supplied gift address differs from the one its secret derives on this network.
    GiftAddressMismatch,
    /// The gift account holds no coin and has paid nothing out.
    NothingToSweep,
    /// An unsigned sweep already records a different receiving address.
    GiftRecipientMismatch,
    /// The sweep being resumed holds no signature: it never signed, or the
    /// one it signed was proven dead and dropped. Its destination has to be
    /// checked again before it signs ([`WalletService::prepare_gift_sweep`]).
    GiftSweepUnsigned,
    /// Another copy swept the gift, on validator-attested inclusion evidence:
    /// either this copy never signed, or a different sigil spent its key.
    AlreadySwept,
    /// The names service failed or refused.
    Names(names::ClientError),
    /// Not an X handle.
    BadHandle,
    /// Not an X account's numeric id: 1 to 32 ASCII digits.
    BadAccount,
    /// The names service answered for a registered handle with a bundle the
    /// wallet will not pay.
    BadNameRequest(&'static str),
    /// No tip of this wallet's waits in escrow for the handle.
    NoTipWaiting,
    /// The names service now names another wallet for a handle than the
    /// one whose bundle this wallet kept for it ([`crate::TipPayee`]):
    /// another name key or X account, or none. The kept bundle is not
    /// replaced until the caller forgets it
    /// ([`WalletService::forget_handle`]).
    NameKeyChanged {
        handle: String,
    },
    /// The wallet keeps as many escrow records as it can
    /// ([`crate::ESCROWS_KEPT`]) and none of them can be dropped: each is
    /// open, being swept, or the latest of its handle.
    EscrowsFull,
    /// The requested tip batch is invalid or its token already names a different batch.
    BadTipBatch(&'static str),
    /// A take-back of an escrow account whose tip is not credited to it yet:
    /// not finalised, so neither its kept proof nor the courier credits it.
    /// Nothing was swept; try again once it lands.
    TipsLanding {
        handle: String,
    },
    /// The tip to `handle` was escrowed for the names service at `escrowed`
    /// (an origin, [`crate::names::service_origin`]), and another is
    /// configured now (`configured`, its origin; `None` when none is): its
    /// escrow's secret goes to no other service, so nothing was sent. The
    /// tip stays landing, and can be taken back; configured with that
    /// service again, the wallet hands it over.
    NamesServiceChanged {
        handle: String,
        escrowed: String,
        configured: Option<String>,
    },
    /// Where a tip to the handle would go is not where the caller confirmed
    /// ([`crate::service::ConfirmedRoute`]): nothing was paid.
    TipRouteChanged {
        handle: String,
    },
    /// A sigil signed and saved was held back from the publisher: what the
    /// escrow account a take-back runs answers, so that the sender's backup
    /// holds the signed sweep before it is submitted. `sigil` names the
    /// signed transaction held ([`Submission::Only`]), the one an attempt
    /// allowed it may send. A take-back returns it to a caller only when
    /// its backups never caught up with the sweeps it signed.
    SubmissionHeld {
        sigil: Digest,
    },
}

/// What a failed `pay`, `give` or `withdraw` did ([`Error::payment_outcome`]),
/// as the wallet knows it, whatever another caller of the wallet did
/// meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentOutcome {
    /// Its coins are in the wallet, and it must never be made again: the
    /// wallet's own publishing finishes it.
    Made,
    /// The call made nothing: refused before any coin, or its coins
    /// unmade. A payment already made under its intent
    /// ([`Error::IntentPaid`]) or interrupted earlier
    /// ([`Error::PaymentInterrupted`]) stands, but is not this call's.
    NotMade,
    /// Storage could not confirm whether the payment was kept.
    Unknown,
}

impl Error {
    /// What the failed payment, gift or withdrawal this error ends did. Only
    /// a failure after its coins were saved ([`Error::PaymentAfterSpend`],
    /// [`Error::WithdrawalAfterSpend`]) made one, and only storage that
    /// could not confirm the outcome ([`Error::PaymentOutcomeUncertain`])
    /// leaves it unknown: `pay` and `withdraw` unmake the coins of any other
    /// failure, and refuse everything else before making any.
    pub fn payment_outcome(&self) -> PaymentOutcome {
        match self {
            Error::PaymentAfterSpend { .. } | Error::WithdrawalAfterSpend { .. } => {
                PaymentOutcome::Made
            }
            Error::PaymentOutcomeUncertain => PaymentOutcome::Unknown,
            _ => PaymentOutcome::NotMade,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Storage(e) => write!(f, "keyfile storage: {e}"),
            Error::Rpc(e) => e.fmt(f),
            Error::Publisher(e) => e.fmt(f),
            Error::Courier(e) => e.fmt(f),
            Error::Bridge(e) => e.fmt(f),
            Error::Payout(e) => e.fmt(f),
            Error::Policy(e) => write!(f, "the bridge would not pay this withdrawal: {e}"),
            Error::WithdrawalScriptReused { payment } => write!(
                f,
                "this wallet already withdrew to this script (withdrawal {payment}): payouts are public on L1, so a second one to the same script is linked to the first; withdraw to a fresh address, or allow the reuse explicitly"
            ),
            Error::Lightning(reason) => write!(f, "cannot pay over Lightning: {reason}"),
            Error::TokenRequired => f.write_str(
                "this bridge needs a withdrawal token: post on X to unlock withdrawals first",
            ),
            Error::Tokens(e) => e.fmt(f),
            Error::TokenRefused(reason) => write!(
                f,
                "the bridge will not take this withdrawal token ({reason}); no coin was made"
            ),
            Error::WithdrawalsShut(shut) => write!(f, "{shut}; no coin was made"),
            Error::BadAcknowledgement => write!(
                f,
                "the bridge's acknowledgement does not verify under the bridge key this withdrawal was made for"
            ),
            Error::WrongClaim => write!(f, "the bridge acknowledged another claim"),
            Error::WrongPayout => write!(
                f,
                "the bridge payout does not match this withdrawal's destination, value or settlement evidence"
            ),
            Error::PaymentAfterSpend { ids, cause } => write!(
                f,
                "payments {ids:?} are recorded in this wallet, and its next sigil pays them; \
                 publication is incomplete: {cause}; do not pay again; `publish` sends the \
                 sigil, the same one if it was signed, then `ratchet`"
            ),
            Error::PaymentOutcomeUncertain => write!(
                f,
                "payment storage could not be confirmed; reopen the wallet and check payment history before retrying"
            ),
            Error::IntentPaid { intents, ids } => write!(
                f,
                "nothing was paid now: {intents:?} were already paid, as payments {ids:?} in \
                 this wallet's history"
            ),
            Error::InvalidIntent => write!(
                f,
                "a payment intent is 1 to {} bytes, and is named once in a payment",
                crate::wallet::INTENT_ID_BYTES
            ),
            Error::IntentConflict { intent } => write!(
                f,
                "the payment intent {intent} was given to a Lightning payment of other terms"
            ),
            Error::InvalidNote => write!(
                f,
                "a payment note is at most {} bytes, and goes only with an anonymous payment handed over through a courier",
                crate::message::MAX_NOTE_BYTES
            ),
            Error::PaymentInterrupted { ids } => write!(
                f,
                "nothing was paid now: an earlier pay or withdraw was cut short after it signed, \
                 and its payments {ids:?} are recorded in this wallet and stand; `publish` sends \
                 their sigil, then `ratchet`, and `withdrawals` claims a withdrawal among them; \
                 pay or withdraw again only to do so a second time"
            ),
            Error::WithdrawalAfterSpend { id, key, cause } => write!(
                f,
                "withdrawal {id} (key {}) is already recorded in this wallet; publication may be incomplete: {cause}; do not repeat withdraw; recover this withdrawal with `wallet publish`, `wallet ratchet`, then `wallet withdrawals`",
                hex::encode(key)
            ),
            Error::Request(e) => e.fmt(f),
            Error::Wallet(e) => e.fmt(f),
            Error::Balance(e) => e.fmt(f),
            Error::WindowBounds(e) => e.fmt(f),
            Error::NoWallet(at) => write!(f, "no wallet at {at} (run `init` first)"),
            Error::NoBackup => write!(f, "no backup of a wallet with these words"),
            Error::BackupConflict => write!(
                f,
                "the backup at the courier is not an older state of this wallet — another copy \
                 of it has moved on — so it was left in place"
            ),
            Error::BackupTooLarge => write!(
                f,
                "the wallet's backup is larger than the courier keeps; its keyfile still holds it all"
            ),
            Error::BackupAwaitsIncoming => write!(
                f,
                "the backup at the courier holds a pending coin sent with a note that this copy of \
                 the wallet has no room for while its own pending coins wait to land; it was left \
                 in place and is replaced once they land or are dropped"
            ),
            Error::WalletExists(at) => write!(f, "a wallet already exists at {at}"),
            Error::AddressNotIssued { index, issued } => write!(
                f,
                "index {index} has not been issued (issued: 0..{issued}); use `address --new`"
            ),
            Error::NotOurAddress => write!(f, "the request is not for an address of this wallet"),
            Error::MissingConfig(what) => write!(f, "{what}"),
            Error::UntrustedRoot => AttestError::Untrusted.fmt(f),
            Error::Unattested => AttestError::Unknown.fmt(f),
            Error::NotAValidator => AttestError::NotAValidator.fmt(f),
            Error::WrongValidator { served } => AttestError::WrongValidator {
                served: served.clone(),
            }
            .fmt(f),
            Error::PendingReceiptRejected => f.write_str(
                "the pending coin's receipt does not verify under the network's publisher key; \
                 check publisher_key under L1 sequencing, or the validator's service key under \
                 validator sequencing, where the validator is the publisher",
            ),
            Error::InvalidProof(what) => f.write_str(what),
            Error::Pruned(what) => f.write_str(what),
            Error::PublisherBehind => write!(
                f,
                "the publisher has not yet scanned the block the sigil's anchor names; the \
                 finalisation stays pending — `publish` again once it has caught up"
            ),
            Error::PublisherConflict => write!(
                f,
                "the publisher holds a different sigil under this account's key — probably \
                 signed by an older copy of this wallet; the account is stuck until the \
                 publisher's operator intervenes"
            ),
            Error::SpentByAnotherCopy => write!(
                f,
                "the ledger holds a different sigil under this account's key — another copy of \
                 this wallet published first, so this copy's pending sigil can never land; \
                 continue from that copy (its keyfile, or its backup)"
            ),
            Error::StaleWallet => write!(
                f,
                "the ledger already holds a sigil under this account's next key: this wallet is \
                 an older state of the account than the one that published it (a backup made \
                 before its last payment, or a copy left behind), and cannot sign; continue \
                 from the newer keyfile or backup"
            ),
            Error::OtherConsensus(e) => AttestError::OtherConsensus(e.clone()).fmt(f),
            Error::OtherNetwork { wallet, configured } => write!(
                f,
                "this wallet was made on network {wallet}, but the configured network is \
                 {configured}: its account belongs to that network's ledger and cannot be used \
                 on this one. If the network was started over, create a new wallet; otherwise \
                 check the DA marker, consensus settings and pinned keys"
            ),
            Error::PublisherBacklogged => write!(
                f,
                "the publisher is backlogged; the finalisation stays pending — publish again later"
            ),
            Error::NotOnLedger => write!(
                f,
                "not (yet) on the ledger — the publisher may still be flushing, the block may \
                 not be scanned yet, or the nullifier expired from the vRPC window (configure an \
                 archive)"
            ),
            Error::NothingPending => {
                write!(f, "nothing to ratchet on: no finalisation is pending")
            }
            Error::ForeignDelivery => write!(f, "courier results belong to another wallet"),
            Error::NoSuchPayment(id) => write!(f, "no sent payment with id {id}"),
            Error::NeedsProof => write!(
                f,
                "a coin code is not enough to credit a coin — ask the sender for their coin \
                 proof (`deliver`, once their payment is ratcheted on)"
            ),
            Error::NoDestination => write!(
                f,
                "the payee names no courier: give a courier or a file for its proof"
            ),
            Error::NoOpening(id) => write!(
                f,
                "payment {id} has no recipient opening for sealing its handoff"
            ),
            Error::NoCourier => write!(
                f,
                "the contact's request names no courier to send a request through"
            ),
            Error::NoSuchContact(id) => write!(f, "no contact {id}"),
            Error::ContactNotRemoved { id, cause } => write!(
                f,
                "contact {id} was not removed: a request sent to it could not be cancelled \
                 ({cause}); try again"
            ),
            Error::ContactPending(id) => write!(
                f,
                "contact {id} has not accepted the introduction yet; wait for it"
            ),
            Error::AlreadyContact(id) => write!(f, "the card is already contact {id}'s"),
            Error::OwnCard => write!(f, "the card is an address of this wallet's own"),
            Error::DisclosureChanged { .. } => write!(
                f,
                "Who is told or whether your card goes has changed; nothing was sent. Review the \
                 payment and slide again"
            ),
            Error::CardNeedsCourier { .. } => write!(
                f,
                "A card goes only with a payment handed over through a courier; nothing was sent. \
                 Send it without your card"
            ),
            Error::RequestAlreadySettled => write!(
                f,
                "This request was already paid or dismissed, or is in this payment twice; nothing \
                 was sent"
            ),
            Error::NotACard => write!(f, "not a contact card: this is a payment request"),
            Error::NoSuchIntroduction => write!(f, "no introduction from this card is waiting"),
            Error::NoSuchRequest => write!(f, "no request with this hash was sent to the contact"),
            Error::WrongNetwork => write!(f, "the card is for another network"),
            Error::CourierMismatch { requested, given } => write!(
                f,
                "the payee pulls from {requested}, not {given}; a proof posted there never \
                 reaches it"
            ),
            Error::Io(e) => write!(f, "handoff file: {e}"),
            Error::BadGift => write!(f, "a gift secret is 32 hex digits"),
            Error::GiftAddressMismatch => write!(
                f,
                "the gift address does not match its secret on this network"
            ),
            Error::NothingToSweep => write!(
                f,
                "the gift account holds no coin: its proof has not reached the courier yet"
            ),
            Error::GiftRecipientMismatch => {
                f.write_str("this gift was prepared for a different receiving address")
            }
            Error::GiftSweepUnsigned => f.write_str(
                "this gift's sweep is not signed: its destination is checked before it signs",
            ),
            Error::AlreadySwept => write!(f, "this gift was already received"),
            Error::Names(e) => e.fmt(f),
            Error::BadHandle => write!(f, "not an X handle: 1 to 15 letters, digits or _"),
            Error::BadAccount => write!(f, "not an X account id: 1 to 32 digits"),
            Error::BadNameRequest(why) => write!(f, "the names service's answer: {why}"),
            Error::NoTipWaiting => write!(f, "no tip of this wallet's waits for that handle"),
            Error::NameKeyChanged { handle } => write!(
                f,
                "@{handle}'s key changed: the names service no longer names the wallet this \
                 wallet paid before for that handle"
            ),
            Error::BadTipBatch(reason) => write!(f, "invalid tip batch: {reason}"),
            Error::EscrowsFull => write!(
                f,
                "this wallet keeps {} escrowed tips' records already and can drop none: take \
                 some back, or wait for them to be claimed or expire",
                crate::ESCROWS_KEPT
            ),
            Error::TipsLanding { handle } => write!(
                f,
                "the tip to @{handle} has not landed in its escrow account yet: nothing was \
                 taken back; try again once it has"
            ),
            Error::NamesServiceChanged {
                handle,
                escrowed,
                configured,
            } => write!(
                f,
                "the tip to @{handle} was escrowed with the names service at {escrowed}, and {} \
                 is configured now: nothing was sent to it. Configure {escrowed} again to hand \
                 the tip over, or take it back",
                configured.as_deref().unwrap_or("no names service")
            ),
            Error::TipRouteChanged { handle } => write!(
                f,
                "where a tip to @{handle} goes changed since it was confirmed: nothing was paid; \
                 check the handle again"
            ),
            Error::SubmissionHeld { .. } => write!(
                f,
                "the signed sigil is saved and was held back from the publisher until a backup \
                 holds it: try again"
            ),
            Error::BadHandoff => write!(
                f,
                "this wallet cannot open the sealed coin handoff on this network"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Error::Storage(e)
    }
}
impl From<rpc::ClientError> for Error {
    fn from(e: rpc::ClientError) -> Self {
        match e {
            rpc::ClientError::OtherConsensus(e) => Error::OtherConsensus(e),
            e => Error::Rpc(e),
        }
    }
}
impl From<AttestError> for Error {
    fn from(e: AttestError) -> Self {
        match e {
            AttestError::Client(e) => Error::Rpc(e),
            AttestError::Unknown => Error::Unattested,
            AttestError::Untrusted => Error::UntrustedRoot,
            AttestError::NotAValidator => Error::NotAValidator,
            AttestError::WrongValidator { served } => Error::WrongValidator { served },
            AttestError::OtherConsensus(e) => Error::OtherConsensus(e),
        }
    }
}
impl From<publisher::ClientError> for Error {
    fn from(e: publisher::ClientError) -> Self {
        Error::Publisher(e)
    }
}
impl From<courier::ClientError> for Error {
    fn from(e: courier::ClientError) -> Self {
        Error::Courier(e)
    }
}
impl From<lightning::ClientError> for Error {
    fn from(e: lightning::ClientError) -> Self {
        Error::Payout(e)
    }
}
impl From<bridge::ClientError> for Error {
    fn from(e: bridge::ClientError) -> Self {
        Error::Bridge(e)
    }
}
impl From<names::ClientError> for Error {
    fn from(e: names::ClientError) -> Self {
        Error::Names(e)
    }
}
impl From<RequestError> for Error {
    fn from(e: RequestError) -> Self {
        Error::Request(e)
    }
}
impl From<WalletError> for Error {
    fn from(e: WalletError) -> Self {
        Error::Wallet(e)
    }
}
impl From<BalanceError> for Error {
    fn from(e: BalanceError) -> Self {
        Error::Balance(e)
    }
}
impl From<InvalidWindowBounds> for Error {
    fn from(e: InvalidWindowBounds) -> Self {
        Error::WindowBounds(e)
    }
}

/// The keyfile storage holds, as far as this service knows: the one it last
/// saved, read when it opened, or read back after a save that returned an
/// error ([`WalletService::save_bytes`]). It is never a revision only memory
/// has, nor one storage no longer holds.
struct Committed {
    keyfile: Vec<u8>,
    /// The balance it holds.
    balance: Value,
    /// Whether a save that succeeded wrote it. A keyfile read when opening
    /// may be one a save that returned an error put there (renamed into
    /// place, its directory not synced), and so may one read back after a
    /// save that failed; until a save succeeds, a step that waits for a
    /// durable save saves first ([`WalletService::ensure_saved`]).
    durable: bool,
}
#[path = "tips.rs"]
mod tips;
use tips::Tipping;
pub use tips::{
    ClaimAttempt, Claims, ConfirmedRoute, EXHAUSTED_FOR_SECS, MAX_TIP_RECIPIENTS, Payout,
    PayoutState, Recovered, Resolved, TakenBack, Tip, TipChange, TipRoute, TipStatus, Tipped,
};

/// Whether publication maintenance changed only retry metadata or a visible link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationRefresh {
    Unchanged,
    Attempted,
    Linked,
}

/// A wallet and the network it operates on.
pub struct WalletService<P: AccountProver = Mock> {
    wallet: Wallet<P>,
    network: Network,
    transport: SharedTransport,
    storage: Arc<dyn Storage>,
    clock: Option<SharedClock>,
    /// How far the couriers' clocks are ahead of this wallet's own, which
    /// courier clients keep up to date ([`CourierClient::with_clock`]).
    courier_skew: Arc<AtomicI64>,
    /// Exact public URL and the host's direct client for payment posts only.
    local_delivery: Option<(String, CourierClient)>,
    /// What receiving remembers of the proofs it has checked.
    proofs_seen: ProofsSeen<P>,
    listeners: Vec<Listener>,
    /// [`Self::before_receipt_saved`].
    receipt_hook: Option<ReceiptHook>,
    /// The courier entries dealt with or listed this session, skipped by
    /// later pulls: by courier, mailbox index and entry. An entry is named
    /// by its envelope's digest, so the same envelope held at two couriers
    /// is two entries, each taken and deleted where it is.
    seen: HashSet<(String, u32, Digest)>,
    /// Contact changes whose save returned an error and must be confirmed
    /// before a rotation update or acknowledgement is posted.
    unconfirmed_contact_saves: HashSet<ContactId>,
    /// Contacts whose rotation state was loaded from a keyfile this session
    /// has not saved: it is confirmed before the rotation steps that act on
    /// it: posting a staged update, acknowledging an applied one again,
    /// consuming an acknowledgement, and sending a message to a contact
    /// whose rotation is pending or applied. A completed rotation of this
    /// wallet's own card costs other messages nothing.
    unconfirmed_loaded_rotations: HashSet<ContactId>,
    /// Couriers every issued address is also collected at, besides the
    /// wallet's own and the contacts'. Session state: it names nothing in a
    /// card.
    collect_couriers: Vec<String>,
    /// Registered handles whose bundle a tip found used up for this wallet
    /// (`503 exhausted`, or only a legacy shared one), with the account and
    /// key `/key` named then and when: for [`EXHAUSTED_FOR_SECS`],
    /// while `/key` names the same account and key, they resolve to the
    /// escrow route ([`crate::service::Resolved::Exhausted`]) without a
    /// take. Session state.
    pub(crate) handles_exhausted: HashMap<String, tips::ExhaustedHandle>,
    /// What storage holds ([`Committed`]), kept apart from the wallet in
    /// memory, which a save that failed can leave ahead of it: what a backup
    /// uploads, and what a pull and every step that waits for a durable save
    /// compare the wallet with. `None` while nothing is known to be held
    /// (storage could not be read back after a save that failed): whatever
    /// reads it waits for a save that succeeds.
    committed: Option<Committed>,
    /// The revision of a save of Lightning payments' states whose outcome
    /// is not known: its caller stopped waiting for it, or it failed and
    /// storage could not be read back. It may have written them all the
    /// same ([`Self::settle_lightning`]).
    lightning_in_doubt: Option<u64>,
    /// The contacts a fresh introduction found during this pull asked for a
    /// variant of the acceptance again, posted at its end.
    answered: Vec<ContactId>,
    /// While an entry is taken ([`Self::take_entry`]), the wallet as of the
    /// last save storage holds (one that succeeded, or one read back after
    /// it failed), or as it was when the entry was opened: what a failed save
    /// of the entry rolls back to, so a rollback never undoes a save made
    /// while acting on the entry.
    checkpoint: Option<Wallet<P>>,
    /// Introductions posted to this wallet's public card, waiting for its
    /// user's decision.
    introductions: Vec<Introduction>,
    /// While an entry is taken ([`Self::take_entry`]), the introductions as
    /// they were before it pushed the oldest out of the list
    /// ([`INTRODUCTIONS_KEPT`]): a failed save that rolls the wallet back,
    /// and with it the record of what the oldest carried that this wallet
    /// paid, lists it again ([`Self::persist_or_restore`]).
    listed_before: Option<Vec<Introduction>>,
    /// Whether the publisher's consensus has matched the [`Network`]'s,
    /// which [`Self::publish`] checks once.
    consensus_checked: bool,
    /// The hash of the backup the backup courier is known to hold, once
    /// known this session.
    backed_up: Option<Digest>,
    /// Whether the wallet may have changed since its backup was uploaded, or
    /// this session has not uploaded it yet.
    backup_due: bool,
    /// Whether the courier refused the backup as too large since the wallet
    /// last changed: it is not sealed and sent again until it changes.
    backup_too_large: bool,
    /// Whether the running wallet unmade a payment whose caller stopped
    /// waiting ([`ActivePayment`]) and has not saved since: storage may
    /// still hold that payment ([`Self::settle`]).
    unmade_unsaved: bool,
    /// The wallet as it was before a sigil was signed, until a save holds
    /// the signed state.
    unsaved_sign: Option<Box<Wallet<P>>>,
    /// That unsigned wallet, when a payment's caller stopped waiting while
    /// the save of its sigil was under way ([`ActivePayment`]): whether
    /// storage holds the sigil is settled by reading it back before
    /// anything goes on from either ([`Self::settle`]).
    sign_in_doubt: Option<Box<Wallet<P>>>,
    /// The most tiles asked for in one page of a lifetime range
    /// ([`Self::check_lifetime_uniqueness`]).
    range_page_tiles: NonZeroU32,
    /// Which sigil [`Self::publish`] may submit once it is signed and saved
    /// ([`Submission`]): held on the escrow account a take-back runs, whose
    /// owner backs itself up first.
    pub(crate) submission: Submission,
    /// Sent payments whose last courier delivery this session was refused
    /// for a full mailbox or a rate limit, which the automatic delivery
    /// passes wait out.
    refused: HashMap<u64, Refusal>,
    /// Sent payments whose last shared delivery attempt this session failed
    /// ([`Self::deliver_shared_observed`]): its upload, its preparation or
    /// the save of its acknowledgement. Each holds what orders later passes
    /// ([`FailedDelivery`], [`Self::delivery_order`]). Dropped once a
    /// delivery is saved.
    delivery_failed: HashMap<u64, FailedDelivery>,
    /// How many shared delivery attempts have failed this session.
    delivery_failures: u64,
    /// By courier URL, where its last pull stopped scanning its mailboxes
    /// before the last ([`ListResume`]): the first mailbox left unlisted (a
    /// `429` once this address has listed its budget of mailboxes, say), or
    /// the entry whose fetch was refused for the rate limit. The next pull
    /// goes on from there to the last mailbox, and pulls only the couriers
    /// held here, so a wallet with more mailboxes than one pull reaches
    /// still reaches every one, and a caller pulling again at once spends
    /// its budget neither on mailboxes and entries just scanned nor on
    /// couriers scanned to their end (couriers on one node share its
    /// budgets). Dropped by a pull that reaches the last mailbox, and by a
    /// failure to reach the courier, after which the next pull is a full
    /// one.
    list_resume: HashMap<String, ListResume>,
    /// Whether the next pull pulls every courier: set by a pull that went
    /// on with unfinished couriers only and moved none of them on, so that
    /// a courier refusing every pull does not keep the others from being
    /// pulled.
    pull_all_next: bool,
}

/// A sent payment whose last shared delivery attempt failed, as the passes
/// order it ([`WalletService::delivery_order`]).
#[derive(Debug, Clone, Copy)]
struct FailedDelivery {
    /// The number of that failure in the session's count: least recently
    /// failed first.
    failure: u64,
    /// Whether, since it failed, a pass holding it has attempted a transfer
    /// that had not failed: it has given way once, and is owed the lead of
    /// the next pass that holds both kinds.
    yielded: bool,
}

/// The order of one shared delivery pass ([`WalletService::delivery_order`]).
struct DeliveryOrder {
    /// The pass's transfers in order: the lead if there is one, those that
    /// had not failed, then the other failed ones.
    ids: Vec<u64>,
    /// Whether a failed transfer was moved to the front of the pass.
    lead: bool,
    /// How many of the pass's transfers had not failed when it was ordered.
    fresh: usize,
    /// The pass's transfers that had failed when it was ordered.
    failed: Vec<u64>,
    /// Whether an attempt of this pass has already made them owed a lead.
    given_way: bool,
}

impl DeliveryOrder {
    /// A pass of at most one transfer, which has no order to choose: ranked
    /// as one that had not failed, it is not read from the wallet.
    fn unranked(ids: Vec<u64>) -> Self {
        debug_assert!(ids.len() <= 1);
        Self {
            fresh: ids.len(),
            ids,
            lead: false,
            failed: Vec::new(),
            given_way: false,
        }
    }
}

/// A courier refusing a payment's delivery for a full mailbox or a rate
/// limit, in a row. Retried on every pass, a delivery to a full mailbox
/// would spend the courier's per-mailbox budget for this address in
/// minutes and then wait for it after the mailbox has room, so the passes
/// back off: 15 s after the first refusal, doubling to an hour, past the
/// 45 minutes the courier takes to restore one post of that budget. Any
/// other failure (a proxy's `502`) keeps the refusal until a delivery lands.
#[derive(Debug, Clone, Copy)]
struct Refusal {
    /// Whether the mailbox was full when the courier last said why.
    mailbox_full: bool,
    refusals: u32,
    /// When the passes try again, in Unix seconds; at once with no clock.
    due: Option<u64>,
}

impl Refusal {
    fn backoff(refusals: u32) -> u64 {
        (15u64 << refusals.saturating_sub(1).min(8)).min(60 * 60)
    }
}

/// Which signed sigil [`WalletService::publish`] may hand the publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    /// Whichever it signs or resends: every wallet's own payments.
    Any,
    /// Only the transaction with this hash ([`sigil_id`]), none if `None`;
    /// any other is saved and answered [`Error::SubmissionHeld`] with its
    /// hash. What a take-back's escrow account runs under, allowed only
    /// the sweep its owner's backup was just uploaded holding: a sweep
    /// signed again (its anchor gone stale) is held for a backup of its own.
    Only(Option<Digest>),
}

/// The hash a held sigil is named by: of the whole signed transaction, so a
/// replacement signed over the same state is another.
/// The ledger a prepared sigil anchors at, which its receipt is checked at
/// ([`ReceiptKey::verify`]); `None` for a finalisation, which has no receipt.
fn sigil_anchor(statement: &PrepareStatement) -> Option<&LedgerRef> {
    match statement {
        PrepareStatement::Sigil { sigil_anchor, .. } => Some(sigil_anchor),
        PrepareStatement::Finalised(_) => None,
    }
}

pub(crate) fn sigil_id(tx: &Transaction) -> Digest {
    glass_core::hash::hash(glass_core::hash::Untagged, &[&tx.to_bytes()])
}

/// A payment handed to this wallet before its sigil landed: a
/// [`PendingCoin`] whose prepare proof and coin opening verified and whose
/// receipt verified under [`Network::pinned_publisher`], kept with the wallet
/// ([`Wallet::incoming`]) until the sigil lands and
/// [`WalletService::complete_incoming`] credits the coin, or the sigil can no
/// longer land. Preconfirmed, like the payer's side of it: the admitting
/// party promised the sigil will land, and the opening shows the coin is in
/// the state it commits to. Not in the balance until credited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub code: CoinCode,
    /// The nullifier of the sigil that will finalise the coin.
    pub nullifier: Nullifier,
    /// When the courier took the handoff, in Unix seconds, if it came
    /// through one.
    pub posted_at: Option<u64>,
}

/// A payment request a contact sent this wallet, still open: a view of its
/// record ([`crate::contacts::ReceivedRequest`]), which the keyfile keeps
/// until it is paid, dismissed or cancelled, whatever the courier still
/// holds. A request is sealed and authenticated under a card key of the
/// contact that sent it, so it is named by that sender ([`Self::from`]);
/// the courier cannot read it. The same signed request sent by two contacts
/// is listed once for each ([`Self::id`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested {
    pub request: PaymentRequest,
    /// When the courier took its first message, in Unix seconds.
    pub posted_at: u64,
    /// The contact whose card key authenticated it.
    pub from: ContactId,
    hash: Digest,
}

impl Requested {
    /// The request hash, which names the request in tombstones and
    /// cancellations, and names what a payment pays.
    pub fn hash(&self) -> Digest {
        self.hash
    }

    /// Who asked for what: the request hash and the contact that sent it.
    pub fn id(&self) -> RequestId {
        RequestId {
            hash: self.hash,
            from: self.from,
        }
    }
}

/// The mailbox a coin arrived at: the issued index it was collected under
/// and its opening, carried along the receive path so that nothing on it
/// looks the index up again ([`Wallet::index_of_mailbox`] derives a key per
/// issued address).
#[derive(Debug, Clone, Copy)]
struct At {
    index: u32,
    opening: MailboxOpening,
}

/// What a pull did with an entry it opened.
enum Taken {
    /// Listed for the user, and left in the courier meanwhile: skipped for
    /// the rest of the session.
    Kept,
    /// Left in the courier and opened again by the next pull: an update
    /// whose acknowledgement may be lost.
    Again,
    /// Dealt with, and to be deleted from the courier: the coin it handed
    /// over, if it was credited at once.
    Done(Option<Box<Received>>),
}

/// How many introductions [`WalletService::introductions`] keeps for the
/// session, the newest, so that anyone posting to the public card cannot grow
/// the list without end. Nothing from a card no contact holds is saved.
pub const INTRODUCTIONS_KEPT: usize = 50;

/// The most tiles a wallet asks for in one page of a lifetime range
/// ([`WalletService::set_range_page_tiles`]). A tile, with its fixed-depth
/// paths, is about 3 KB, so a page is about 3 MiB, well inside what the
/// wallet takes in one response (16 MiB); a range of any length is taken a
/// page at a time.
pub const RANGE_PAGE_TILES: u32 = 1023;

/// How many verified prepare proofs, and how many failed proofs,
/// [`ProofsSeen`] keeps each: the newest, so that junk posted to a mailbox
/// cannot grow them without end.
const PROOFS_REMEMBERED: usize = 256;

/// The exact verified preparation for each sigil and the hashes of failed
/// proofs, held for the session. A later handoff can reuse verification of
/// the same preparation. A failure is scoped to its proof because anyone
/// holding a sigil's receipt can attach it to another preparation.
struct ProofsSeen<P: AccountProver> {
    verified: HashMap<Digest, Prepared<P>>,
    verified_order: VecDeque<Digest>,
    failed: HashSet<Digest>,
    failed_order: VecDeque<Digest>,
}

impl<P: AccountProver> Default for ProofsSeen<P> {
    fn default() -> Self {
        Self {
            verified: HashMap::new(),
            verified_order: VecDeque::new(),
            failed: HashSet::new(),
            failed_order: VecDeque::new(),
        }
    }
}

impl<P: AccountProver> ProofsSeen<P> {
    fn sigil(sigil: &Sigil) -> Digest {
        hash(Untagged, &[&glass_core::wire::encode(sigil)])
    }

    fn verified(&self, sigil: &Sigil) -> Option<&Prepared<P>> {
        self.verified.get(&Self::sigil(sigil))
    }

    fn verify_succeeded(&mut self, sigil: &Sigil, prepared: &Prepared<P>) {
        let key = Self::sigil(sigil);
        if self.verified.insert(key, prepared.clone()).is_none() {
            self.verified_order.push_back(key);
            if self.verified_order.len() > PROOFS_REMEMBERED
                && let Some(oldest) = self.verified_order.pop_front()
            {
                self.verified.remove(&oldest);
            }
        }
    }

    fn failed(&self, hash: &Digest) -> bool {
        self.failed.contains(hash)
    }

    fn verify_failed(&mut self, hash: Digest) {
        if self.failed.insert(hash) {
            self.failed_order.push_back(hash);
            if self.failed_order.len() > PROOFS_REMEMBERED
                && let Some(oldest) = self.failed_order.pop_front()
            {
                self.failed.remove(&oldest);
            }
        }
    }
}

/// Why nothing can be withdrawn, to Bitcoin or over Lightning: the network
/// names no bridge (`Network::withdraw`: `--withdraw` or `[wallet]
/// withdraw`, else `[bridge] addr`, in the CLI; `withdraw` in the browser's
/// `network.json`).
const NO_WITHDRAW: &str = "withdraw is required to withdraw: the bridge at it takes Bitcoin \
    withdrawal claims and names the Lightning payout service";

/// How long [`WalletService::pay`] waits between asks for its sigil under L1
/// sequencing, where a block takes a DA block.
const POLL: Duration = Duration::from_secs(5);

/// [`POLL`] under validator sequencing, where a block takes seconds.
const POLL_VALIDATOR_SEQUENCED: Duration = Duration::from_secs(1);

/// How many settled publication keys one
/// [`WalletService::update_ledger_state`] looks up under validator
/// sequencing, rotating fairly through distinct publication keys.
const LINKS_PER_UPDATE: usize = 4;

/// A gift account: a throwaway account whose 16-byte secret travels to the
/// recipient in a link. The account is the one the secret's 12 BIP39 words
/// derive, bound to the genesis root so that nothing but the secret is needed
/// to derive it again; its first address is where the gift is paid.
///
/// Whoever holds the secret holds the gift: the giver keeps it until the
/// recipient sweeps, so the giver can spend the gift again, and anyone who
/// reads the secret on the way can sweep first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gift {
    /// The secret as 32 hex digits.
    pub secret: String,
    /// The account's first address.
    pub address: Address,
}

impl Gift {
    /// A fresh gift secret: 32 hex digits, naming one gift account on each
    /// network ([`Self::from_secret`]).
    pub fn new_secret() -> String {
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let entropy: [u8; 16] = rand::RngExt::random(&mut rng);
        hex::encode(entropy)
    }

    /// A fresh gift account on `network`.
    ///
    /// # Panics
    ///
    /// Panics if `network` has invalid consensus window bounds.
    pub fn generate(network: &Network) -> Self {
        Self::from_secret(network, &Self::new_secret())
            .expect("32 hex digits and valid consensus window bounds")
    }

    /// The gift account `secret` names on `network`: its keys derive from
    /// the secret and the network's genesis root, which its identity binds,
    /// so one secret names a different account, at a different address, on
    /// each network.
    pub fn from_secret(network: &Network, secret: &str) -> Result<Self, Error> {
        let secret = secret.to_ascii_lowercase();
        let address = Self::keys_of(network, &secret)?.address();
        Ok(Self { secret, address })
    }

    /// The keys of the account `secret` names on `network`, derived from the
    /// secret alone: reading a gift or escrow account proves nothing.
    pub(crate) fn keys_of(network: &Network, secret: &str) -> Result<AccountKeys, Error> {
        Ok(AccountKeys::from_mnemonic(
            &Self::mnemonic(network, secret)?,
            network.genesis(),
            network.id(),
        )?)
    }

    /// The gift account's mnemonic: the secret's 16 bytes as entropy.
    fn mnemonic(network: &Network, secret: &str) -> Result<bip39::Mnemonic, Error> {
        network.consensus.check_bounds()?;
        let entropy = hex::decode(secret)
            .ok()
            .filter(|e| e.len() == 16)
            .ok_or(Error::BadGift)?;
        bip39::Mnemonic::from_entropy(&entropy).map_err(|_| Error::BadGift)
    }

    /// The gift account's keys ([`Self::keys_of`]), checked against its
    /// address.
    fn keys(&self, network: &Network) -> Result<AccountKeys, Error> {
        let keys = Self::keys_of(network, &self.secret)?;
        if keys.address() != self.address {
            return Err(Error::GiftAddressMismatch);
        }
        Ok(keys)
    }

    /// The gift account, its genesis proved by `prover`: for a sweep.
    fn checked_wallet<P: AccountProver>(
        &self,
        network: &Network,
        prover: P,
    ) -> Result<Wallet<P>, Error> {
        self.keys(network)?;
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let mnemonic = Self::mnemonic(network, &self.secret)?;
        Ok(
            Wallet::from_mnemonic_with_prover(&mut rng, &mnemonic, network.genesis(), prover)?
                .on_network(network.id()),
        )
    }

    /// The request that pays the gift account, naming `courier` for its proof.
    pub fn request(
        &self,
        network: &Network,
        courier: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        Ok(self.keys(network)?.signed_request(network.chain, courier)?)
    }
}

/// Where a gift stands ([`WalletService::gift_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiftStatus {
    /// Swept: the gift account's first nullifier is in the ledger.
    Claimed,
    /// Not swept, and its coin waits at the courier, as a coin proof or as a
    /// pending coin whose sigil has landed, for `amount` as the entry states.
    Ready { amount: Value },
    /// Not swept, and no such coin at the courier yet.
    NotReady,
}

/// What a [`WalletService::sweep`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    /// Whether the gift account's payment has landed and its coin is in the
    /// courier, pending or as its proof; if not, sweeping again finishes it.
    pub delivered: bool,
}

/// A gift sweep with its network preflight complete: its account caught up
/// over its checked exclusion range, until the receiving wallet has
/// verified the destination and the sweep is signed.
pub struct PreparedGiftSweep<P: AccountProver = Mock> {
    service: WalletService<P>,
    recipient: Option<Address>,
}

impl<P: AccountProver> PreparedGiftSweep<P> {
    /// The receiving address already bound to a saved unsigned payment, if
    /// any. The receiving wallet must still hold this address before signing.
    pub fn recipient(&self) -> Option<Address> {
        self.recipient
    }

    /// Sign and persist the sweep without contacting any network service. A
    /// subsequent [`WalletService::sweep`] finishes the signed payment.
    pub async fn sign(self, to: &PaymentRequest) -> Result<(), Error> {
        let Self {
            mut service,
            recipient,
        } = self;
        service.check_request(to)?;
        match recipient {
            Some(address) if address != to.opening.address() => {
                return Err(Error::GiftRecipientMismatch);
            }
            Some(_) => {}
            None => {
                let amount = to.amount_to_pay(Some(service.wallet.balance()))?;
                let courier = to.courier.clone().ok_or(Error::NoDestination)?;
                service.create_coin(to, None, amount, Some(courier), false, None)?;
            }
        }
        service.wallet.finalise()?;
        service.persist().await
    }
}

impl<P: AccountProver> WalletService<P> {
    /// How long [`Self::pay`] waits between asks for its sigil on this
    /// network.
    fn poll(&self) -> Duration {
        match self.network.consensus.sequencing {
            Sequencing::L1 => POLL,
            Sequencing::Validator => POLL_VALIDATOR_SEQUENCED,
        }
    }

    /// Create a new wallet in `storage`, which must be empty.
    ///
    /// The ID binds the best root the device can get: a vRPC root the
    /// validator attests, else the network's genesis root
    /// ([`Network::genesis`]). A vRPC that is
    /// unreachable or whose root the pinned validator does not attest is
    /// not an error — binding a later
    /// root only shortens the lifetime-uniqueness range a first spend has
    /// to prove. A vRPC, validator and validator URL configured only in part
    /// is an error.
    pub async fn create_with_prover(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        prover: P,
    ) -> Result<(Self, Created), Error> {
        network.consensus.check_bounds()?;
        network.require_identity()?;
        if storage.load().await?.is_some() {
            return Err(Error::WalletExists(storage.describe()));
        }
        let bound = match Self::proofs_for(&network, &transport)? {
            Some(proofs) => {
                // The probe's attested root becomes the account's bound
                // ledger and genesis anchor, where every later lifetime
                // range starts. Its tile is the root's newest block, which
                // names the ledger ([`BlockCommitment::ledger`]).
                match proofs.vrpc_tip().await {
                    Ok(probe) => match proofs.attest_vrpc_tip(&probe).await {
                        Ok(attested)
                            if probe.response.verify(&Nullifier::RESERVED)
                                && StateRoot::of(&probe.response.proof.block.ledger())
                                    == attested.root() =>
                        {
                            Ok(probe.response.proof.block.ledger())
                        }
                        Ok(_) => Err(Some(
                            "the vRPC's root does not open to its ledger; ignoring it".to_string(),
                        )),
                        Err(AttestError::Client(e)) => Err(Some(format!(
                            "could not reach the validator ({e}); creating the account offline"
                        ))),
                        Err(AttestError::OtherConsensus(e)) => {
                            return Err(Error::OtherConsensus(e));
                        }
                        Err(_) => Err(Some(
                            "the pinned validator did not attest the vRPC's root; ignoring it"
                                .to_string(),
                        )),
                    },
                    Err(rpc::ClientError::OtherConsensus(e)) => {
                        return Err(Error::OtherConsensus(e));
                    }
                    Err(e) => Err(Some(format!(
                        "could not reach the vRPC ({e}); creating the account offline"
                    ))),
                }
            }
            None => Err(None),
        };
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let (ledger, binding) = match bound {
            Ok(ledger) => (
                ledger,
                Binding::Root {
                    root: StateRoot::of(&ledger),
                },
            ),
            Err(reason) => (network.genesis(), Binding::Offline { reason }),
        };
        let wallet =
            Wallet::generate_at_with_prover(&mut rng, ledger, prover)?.on_network(network.id());
        // Refuse what the same settings would refuse to reopen, before
        // anything is saved.
        network.check(&wallet)?;
        let mut service = Self::new(wallet, network, transport, storage);
        // A fresh seed has no backup yet.
        service.backed_up = Some(ZERO_DIGEST);
        service.persist().await?;
        let created = Created {
            address: service.wallet.address(),
            identity: service.wallet.identity(),
            binding,
            mnemonic: service.wallet.mnemonic(),
        };
        Ok((service, created))
    }

    /// As [`WalletService::open`], with the keyfile's proofs decided by
    /// `prover`: a keyfile whose stored proofs do not verify under it is
    /// refused.
    pub async fn open_with_prover(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        prover: P,
    ) -> Result<Self, Error> {
        Self::open_loaded(network, transport, storage, |bytes| {
            Wallet::from_keyfile_with_prover(bytes, prover)
        })
        .await
    }

    async fn open_loaded(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        load: impl FnOnce(&[u8]) -> Result<Wallet<P>, WalletError>,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        let bytes = storage
            .load()
            .await?
            .ok_or_else(|| Error::NoWallet(storage.describe()))?;
        let wallet = load(&bytes)?;
        network.check(&wallet)?;
        let mut service = Self::new(wallet, network, transport, storage);
        // A `pay` that never returned and signed nothing is unmade before
        // anything can publish its coins.
        service.unmake_interrupted();
        // Read back, not known durable: what waits for a durable save saves
        // first (ensure_saved).
        service.committed = Some(Committed {
            keyfile: bytes,
            balance: service.wallet.balance(),
            durable: false,
        });
        // A failed save can leave a readable keyfile before its rename is
        // durable. Confirm loaded rotation state before a rotation step uses
        // it on the wire or consumes an acknowledgement: a rotation staged or
        // applied, and one already completed (a second card of ours), whose
        // acknowledgement is deleted once it is read.
        service.unconfirmed_loaded_rotations = service
            .contacts()
            .iter()
            .filter(|contact| contact.mine.len() > 1 || contact.applied_rotation.is_some())
            .map(|contact| contact.id)
            .collect();
        Ok(service)
    }

    /// Which copy of the wallet this is ([`Wallet::instance`]): kept by
    /// every save and by [`Self::reopen`], fresh after every creation,
    /// restore and keyfile import.
    pub fn instance(&self) -> [u8; 16] {
        self.wallet.instance()
    }

    /// Reopen a newer shared keyfile as part of this live session.
    /// Unlike a fresh [`Self::open`], a metadata-only reload retains whether
    /// the session already uploaded (or still owes) a backup. Real wallet
    /// changes keep the new service's backup due. Callers must serialize the
    /// read with shared storage writes, just as when opening a wallet.
    pub async fn reopen(&self, storage: Box<dyn Storage>) -> Result<Self, Error> {
        let mut reopened = Self::open_loaded(
            self.network.clone(),
            self.transport.clone(),
            storage,
            |bytes| self.read_keyfile(bytes),
        )
        .await?;
        reopened.local_delivery.clone_from(&self.local_delivery);
        if reopened.wallet.same_backup_state(&self.wallet) {
            reopened.backed_up = self.backed_up;
            reopened.backup_due = self.backup_due;
            reopened.backup_too_large = self.backup_too_large;
            reopened
                .unconfirmed_contact_saves
                .clone_from(&self.unconfirmed_contact_saves);
            reopened
                .unconfirmed_loaded_rotations
                .clone_from(&self.unconfirmed_loaded_rotations);
        }
        Ok(reopened)
    }

    /// Restore into `storage`, which must be empty, the wallet the 12 backup
    /// `words` derive from its backup at the network's backup courier: the account
    /// as last backed up, checked as a keyfile is, with identity, keys and
    /// addresses derived from the words and the root the backup holds.
    pub async fn restore_with_prover(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        words: &str,
        prover: P,
    ) -> Result<Self, Error> {
        Self::restore_loaded(network, transport, storage, words, |mnemonic, backup| {
            Wallet::from_backup_with_prover(mnemonic, backup, prover)
        })
        .await
    }

    async fn restore_loaded(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        words: &str,
        load: impl FnOnce(&bip39::Mnemonic, &[u8]) -> Result<Wallet<P>, WalletError>,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        network.require_identity()?;
        let mnemonic = &bip39::Mnemonic::parse_in(bip39::Language::English, words.trim())
            .map_err(|_| WalletError::BadMnemonic)?;
        if storage.load().await?.is_some() {
            return Err(Error::WalletExists(storage.describe()));
        }
        let url = network.backup.clone().ok_or(Error::MissingConfig(
            "a backup courier is required to restore a wallet from its words",
        ))?;
        let backup = CourierClient::with_transport(&url, transport.clone(), network.chain.hrp())?
            .with_clock(default_clock(), Arc::default())
            .backup(&Wallet::<Mock>::backup_key_for(mnemonic)?)
            .await?
            .ok_or(Error::NoBackup)?;
        let wallet = load(mnemonic, &backup)?;
        network.check(&wallet)?;
        let mut service = Self::new(wallet, network, transport, storage);
        // The restored wallet is not the backup's: it counts two more
        // addresses issued. So it is saved as a later revision, which is
        // what lets it replace that backup ([`Wallet::precedes`]) from a
        // session that has to read it back, as every one after this does.
        service.wallet.count_revision();
        service.save_bytes(&service.wallet.to_keyfile()).await?;
        service.backed_up = Some(backup_digest(&backup));
        service.backup_due = false;
        Ok(service)
    }

    fn new(
        wallet: Wallet<P>,
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Self {
        Self {
            wallet,
            network,
            transport,
            storage: storage.into(),
            clock: default_clock(),
            courier_skew: Arc::default(),
            local_delivery: None,
            proofs_seen: ProofsSeen::default(),
            listeners: Vec::new(),
            receipt_hook: None,
            seen: HashSet::new(),
            unconfirmed_contact_saves: HashSet::new(),
            unconfirmed_loaded_rotations: HashSet::new(),
            collect_couriers: Vec::new(),
            handles_exhausted: HashMap::new(),
            committed: None,
            lightning_in_doubt: None,
            answered: Vec::new(),
            checkpoint: None,
            listed_before: None,
            introductions: Vec::new(),
            consensus_checked: false,
            backed_up: None,
            // A change saved by an earlier session may not have reached the
            // courier, and each session uploads the backup once to keep it.
            backup_due: true,
            backup_too_large: false,
            unmade_unsaved: false,
            unsaved_sign: None,
            sign_in_doubt: None,
            range_page_tiles: NonZeroU32::new(RANGE_PAGE_TILES).expect("nonzero"),
            submission: Submission::Any,
            refused: HashMap::new(),
            delivery_failed: HashMap::new(),
            delivery_failures: 0,
            list_resume: HashMap::new(),
            pull_all_next: false,
        }
    }

    /// Unmake the payment of a [`Self::pay`] that never returned, if it
    /// signed nothing ([`Wallet::unmake_payment`]); whether it was unmade.
    /// In memory, as a later revision than the keyfile that holds the coins:
    /// the next save stores the wallet without them (a backup makes one
    /// before it uploads, [`Self::back_up`]), and until then every open
    /// unmakes them again. A wallet is opened under its storage's lock
    /// (the keyfile's, or the browser's across tabs), so a record found
    /// there is of a `pay` that is no longer running.
    fn unmake_interrupted(&mut self) -> bool {
        if self.wallet.unmake_payment().is_none() {
            return false;
        }
        self.wallet.count_revision();
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        true
    }

    /// Supply the clock transfers are timestamped with (unix seconds).
    /// Native builds default to the system clock, wasm to the browser's.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = Some(Arc::from(clock));
    }

    /// Be told what changes: balance, confirmations, received coins, anchor
    /// moves. Listeners run synchronously, after the wallet is persisted.
    pub fn subscribe(&mut self, listener: Listener) {
        self.listeners.push(listener);
    }

    /// Have `hook` told of each coin received, by its seed, as soon as it
    /// is verified, before the wallet waits on any service for it (such as
    /// the lookup of the transaction that carried the sender's sigil) and
    /// before it saves it: a pending coin newly kept (or given its note),
    /// or a coin credited whole. Unlike a listener it
    /// runs before the save, so what it records durably is never later
    /// than the coin; a coin whose save then fails it has been told of all
    /// the same. If it fails the coin is not taken, and the receipt fails
    /// with its error, to be made again.
    pub fn before_receipt_saved(&mut self, hook: ReceiptHook) {
        self.receipt_hook = Some(hook);
    }

    fn receipt_noted(&self, coin: &[u8; 32]) -> Result<(), Error> {
        match &self.receipt_hook {
            Some(hook) => hook(coin).map_err(Error::Storage),
            None => Ok(()),
        }
    }

    fn emit(&self, event: Event) {
        for listener in &self.listeners {
            listener(&event);
        }
    }

    fn emit_ledger_state(&self, advance: LedgerStateAdvance) {
        if let LedgerStateAdvance::Advanced { .. } = advance {
            self.emit(Event::LedgerStateUpdated(advance));
        }
    }

    /// A client for the courier at `url` on this wallet's network, signing
    /// at this wallet's clock corrected by the couriers' lead over it.
    fn courier_client(&self, url: &str) -> Result<CourierClient, Error> {
        Ok(
            CourierClient::with_transport(url, self.transport.clone(), self.network.chain.hrp())?
                .with_clock(self.clock.clone(), self.courier_skew.clone()),
        )
    }

    /// Route sealed payment uploads for one public courier to its local
    /// listener. This is host configuration, never taken from a payment
    /// request or saved in a keyfile. Signed operations use the public URL.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_local_delivery(
        &mut self,
        public: &str,
        addr: std::net::SocketAddr,
    ) -> Result<(), Error> {
        check_courier_url(public)?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(courier::ClientError::BadUrl(
                "expected a loopback courier listener".into(),
            )
            .into());
        }
        let local = if addr.port() == 80 {
            format!("http://{}", addr.to_string().trim_end_matches(":80"))
        } else {
            format!("http://{addr}")
        };
        let client = CourierClient::with_transport(
            &local,
            crate::transport::ReqwestTransport::direct(),
            self.network.chain.hrp(),
        )?;
        self.local_delivery = Some((public.to_owned(), client));
        Ok(())
    }

    fn delivery_client(&self, url: &str) -> Result<CourierClient, Error> {
        if let Some((public, client)) = &self.local_delivery
            && url == public
        {
            return Ok(client.clone());
        }
        self.courier_client(url)
    }

    fn mailbox(&self, index: u32) -> Mailbox {
        Mailbox {
            opening: self.wallet.opening_at(index),
            key: self.wallet.mailbox_key(index),
        }
    }

    /// The mailbox of each address this wallet has issued, which it pulls,
    /// with its blind index, grouped by the courier it is collected at: the
    /// wallet's own, or the one the cards and requests kept for contacts name,
    /// and for a contact also the one its last card told it; for a mailbox
    /// kept for a removed contact, only the couriers its record keeps for
    /// that mailbox, whatever courier the wallet moves to later; and every
    /// collection courier. The cards kept for contacts come first, so that a
    /// contact update is applied before the messages sealed under the card it
    /// brings.
    fn mailboxes(&self, default: Option<&str>) -> Vec<(String, Vec<(u32, Mailbox)>)> {
        let contacts = self.wallet.contacts();
        let mut indices: Vec<u32> = (0..self.wallet.addresses_issued()).collect();
        indices.sort_by_key(|&index| !contacts.is_card(index));
        let mut groups: Vec<(String, Vec<(u32, Mailbox)>)> = Vec::new();
        for index in indices {
            // Where the cards tell contacts to post: their own courier, else
            // the one for every contact, else the wallet's.
            let shared = contacts.courier().map(String::as_str).or(default);
            let mut couriers: Vec<&str> = Vec::new();
            match contacts.role(index) {
                Role::Contact(id) => {
                    if let Some(contact) = contacts.get(id) {
                        couriers = contact.couriers(shared, index);
                    }
                }
                // A card given with a payment is collected at the courier it
                // names, which stays as it was given; the public card where
                // the cards name now.
                Role::Public => match contacts.shared_courier(index) {
                    Some(given) => couriers.push(given),
                    None => couriers.extend(shared),
                },
                Role::Other => match contacts.removed_couriers(index) {
                    Some(kept) => couriers.extend(kept.iter().map(String::as_str)),
                    None => couriers.extend(default),
                },
            }
            // Where an entry of a request still open was found in this
            // mailbox, whatever the mailbox is now (a retired public card,
            // say) and whatever courier is set since.
            for courier in contacts.arrival_couriers(index) {
                if !couriers.contains(&courier) {
                    couriers.push(courier);
                }
            }
            for courier in self
                .wallet
                .lookahead_couriers(index)
                .iter()
                .chain(&self.collect_couriers)
            {
                if !couriers.contains(&courier.as_str()) {
                    couriers.push(courier);
                }
            }
            for courier in couriers {
                let mailbox = self.mailbox(index);
                match groups.iter_mut().find(|(url, _)| url == courier) {
                    Some((_, mailboxes)) => mailboxes.push((index, mailbox)),
                    None => groups.push((courier.to_string(), vec![(index, mailbox)])),
                }
            }
        }
        groups
    }

    /// The blind index of this wallet's acknowledged card for the contact a
    /// payment to `recipient` is attributed to ([`Self::attribution`]), whose
    /// key authenticates it. `None` sends it anonymously.
    fn sender_card(&self, recipient: &MailboxOpening) -> Option<u32> {
        self.attribution(recipient)
            .map(|contact| contact.acknowledged_card())
    }

    /// The contacts `recipient` belongs to as far as this wallet knows: the
    /// one holding it as a card, current or earlier, else each contact that
    /// sent a request to its mailbox. Not by its address alone, which anyone
    /// can pair with a mailbox of their own.
    fn payee_contacts(&self, recipient: &MailboxOpening) -> Vec<&Contact> {
        let mailbox = recipient.mailbox();
        let contacts = self.wallet.contacts();
        if let Some(contact) = contacts.holding(mailbox) {
            return vec![contact];
        }
        let mut askers: Vec<ContactId> = contacts
            .received()
            .iter()
            .filter(|r| r.mailbox() == mailbox)
            .map(|r| r.from)
            .collect();
        askers.sort_unstable();
        askers.dedup();
        askers
            .into_iter()
            .filter_map(|id| contacts.get(id))
            .collect()
    }

    /// The contact a payment to `recipient` goes to, as far as this wallet
    /// can tell: the contact whose card `recipient` is, current or earlier,
    /// or the one contact that sent a request to its mailbox, pending or
    /// not; none when several contacts sent requests to that mailbox, as the
    /// records kept say, also after one of those records was dropped
    /// ([`crate::contacts::ReceivedRequest::contested`]): a request says
    /// where the money goes and who asked, not whose mailbox it is, and a
    /// contact passing another's request on cannot be told apart from its
    /// holder. What a payment records as its payee ([`Transfer::payee`]),
    /// and the name front ends give a payee before paying it.
    pub fn payee_at(&self, recipient: &MailboxOpening) -> Option<&Contact> {
        let contacts = self.wallet.contacts();
        let mailbox = recipient.mailbox();
        if let Some(holder) = contacts.holding(mailbox) {
            return Some(holder);
        }
        let [contact] = self.payee_contacts(recipient)[..] else {
            return None;
        };
        (!contacts.contested(mailbox)).then_some(contact)
    }

    /// The contact the sent payment `transfer` went to: the one it recorded
    /// when it was made ([`Transfer::payee`]), else the contact holding the
    /// mailbox it paid as a card, current or earlier (one added since). Never
    /// by the requests the wallet holds to that mailbox now: anyone can send
    /// one naming a mailbox paid before. What a payment is named for; who
    /// asked for it, which does not make the mailbox theirs, so it is not
    /// whom to pay again ([`Self::pay_again_to`]). None for a received coin.
    pub fn payee(&self, transfer: &Transfer) -> Option<&Contact> {
        if transfer.direction != Direction::Sent {
            return None;
        }
        let contacts = self.wallet.contacts();
        transfer.payee.and_then(|id| contacts.get(id)).or_else(|| {
            transfer
                .recipient_opening
                .and_then(|opening| contacts.holding(opening.mailbox()))
        })
    }

    /// The contact who told this wallet it paid the received coin
    /// `transfer`: its card key authenticated the handoff, which the wallet
    /// noted for the coin as it took it, credited at once or kept pending
    /// and credited later ([`Contacts::payer`](crate::contacts::Contacts::payer)).
    /// `None` for a sent payment, for a coin handed over anonymously, by
    /// file or link, or by anyone no contact, and once that contact is
    /// removed. Never the holder of a card attached to the coin
    /// ([`Transfer::payer_card`]): that card shows who delivered this copy
    /// of the handoff, not who spent the coin, since anyone holding the
    /// handoff can send it again with a card of their own.
    pub fn payer(&self, transfer: &Transfer) -> Option<&Contact> {
        if transfer.direction != Direction::Received {
            return None;
        }
        let contacts = self.wallet.contacts();
        contacts
            .payer(&transfer.coin)
            .and_then(|id| contacts.get(id))
    }

    /// The contact the sent payment `transfer` can be paid again to: the one
    /// holding the mailbox it paid as a card, current or earlier, whose
    /// current card a front end then pays. Only a contact's own card links a
    /// mailbox to that contact; a request says who asked, not whose mailbox
    /// it is, so a payment of a contact's request, or of an invoice a contact
    /// passed on, is paid again to nobody, whomever it is named for
    /// ([`Self::payee`]). None for a received coin or a payment to no
    /// request.
    pub fn pay_again_to(&self, transfer: &Transfer) -> Option<&Contact> {
        if transfer.direction != Direction::Sent {
            return None;
        }
        let opening = transfer.recipient_opening?;
        self.wallet.contacts().holding(opening.mailbox())
    }

    /// The contact a payment to `recipient` tells who paid when the payer
    /// asks ([`Recipient::tell_sender`]): the one that can recognise this
    /// wallet's card for it, the contact the payment goes to
    /// ([`Self::payee_at`]: the contact whose card `recipient` is, or the one
    /// contact that sent a request to its mailbox, which the records do not
    /// mark contested). None when that contact has not accepted, since its
    /// public card takes anonymous payments only, or has not confirmed this
    /// wallet's acceptance yet ([`Contact::acceptance_unconfirmed`]), since
    /// it may not hold the card, whether or not a courier took the
    /// acceptance; and none when there is no such contact: only a mailbox's
    /// holder could recognise the card. Front ends name this contact when
    /// offering to tell.
    pub fn attribution(&self, recipient: &MailboxOpening) -> Option<&Contact> {
        self.payee_at(recipient)
            .filter(|contact| !contact.pending && !contact.acceptance_unconfirmed())
    }

    /// Whether a payment to `recipient` can carry a card of this wallet's,
    /// as `pay`'s `attach_card` would attach one: not for a payee that is an
    /// accepted contact (one awaiting this wallet's acknowledgment included,
    /// which [`Self::attribution`] does not name yet), and not where no
    /// courier is known for the card to name. Front ends offer the choice
    /// only where this holds.
    pub fn can_attach_card(&self, recipient: &MailboxOpening) -> bool {
        !self
            .payee_contacts(recipient)
            .iter()
            .any(|contact| !contact.pending)
            && self.card_courier().is_some()
    }

    /// The courier a card shared with a payment names: the contacts'
    /// courier, else the network's. A card that names no courier is one the
    /// payee could not add this wallet from: nothing could be sent to it.
    fn card_courier(&self) -> Option<String> {
        self.wallet
            .contacts()
            .courier()
            .or(self.network.courier.as_ref())
            .cloned()
    }

    /// Carry out what the payer of `recipient` (at `index`) reviewed
    /// ([`Recipient::expect`]): the contact to tell must be the one
    /// [`Self::attribution`] names, and a card must be able to go
    /// ([`Self::can_attach_card`]), or nothing is made. The review then
    /// decides whom the payment tells and whether it carries a card.
    ///
    /// A card goes only with a coin handed over through a courier: a file
    /// carries none ([`Self::detached_handoff_for`]). A payment to be handed
    /// over by file that was to carry one, reviewed or asked for, is refused
    /// ([`Error::CardNeedsCourier`]); the sharing setting gives such a
    /// payment none, so no card is issued and recorded that the payee never
    /// gets.
    fn apply_disclosure(&self, index: usize, recipient: &mut Recipient) -> Result<(), Error> {
        let by_courier = matches!(
            (&recipient.destination, &recipient.to.courier),
            (Some(Destination::Courier(_)), _) | (None, Some(_))
        );
        let Some(Disclosure { tell, attach_card }) = recipient.expect else {
            if !by_courier {
                if recipient.attach_card == Some(true) {
                    return Err(Error::CardNeedsCourier { index });
                }
                recipient.attach_card = Some(false);
            }
            return Ok(());
        };
        if attach_card && !by_courier {
            return Err(Error::CardNeedsCourier { index });
        }
        let opening = &recipient.to.opening;
        if tell.is_some_and(|id| self.attribution(opening).map(|c| c.id) != Some(id))
            || (attach_card && !self.can_attach_card(opening))
        {
            return Err(Error::DisclosureChanged { index });
        }
        recipient.tell_sender = tell.is_some();
        recipient.attach_card = Some(attach_card);
        Ok(())
    }

    /// Whether `listed` still holds `to` open ([`Recipient::listed`]): the
    /// contact's record of exactly this request is open, or the
    /// introduction from that card still carries exactly this request,
    /// which no copy of the wallet has recorded as dismissed from that card
    /// ([`Self::dismiss_introduction`] records it in the keyfile, for that
    /// card alone: the same request listed from another sender stays
    /// payable there).
    fn still_listed(&self, listed: &Listed, to: &PaymentRequest) -> Result<bool, Error> {
        let hash = to.request_hash()?;
        Ok(match listed {
            Listed::Received(id) => {
                id.hash == hash
                    && self
                        .wallet
                        .contacts()
                        .received()
                        .iter()
                        .any(|r| r.id() == *id && r.state == RequestState::Open)
            }
            Listed::Introduced { card, hash: listed } => {
                *listed == hash
                    && !self.wallet.contacts().introduction_dismissed(*card, &hash)
                    && self.introductions.iter().any(|i| {
                        i.card.mailbox() == *card
                            && i.requests
                                .iter()
                                .any(|r| r.request.request_hash().is_ok_and(|h| h == hash))
                    })
            }
        })
    }

    /// Whether payments to payees that are no contact carry a card of this
    /// wallet's for the payee, so that they can add this wallet as a contact.
    pub fn share_card(&self) -> bool {
        self.wallet.contacts().share_card()
    }

    pub async fn set_share_card(&mut self, on: bool) -> Result<(), Error> {
        self.settle().await?;
        self.wallet.contacts_mut().set_share_card(on);
        self.persist().await
    }

    /// The card the payer attached to the received transfer `transfer`: the
    /// payer's card for this wallet, authenticated under its own key, which
    /// [`Self::add_contact`] takes.
    pub fn payer_card(&self, transfer: u64) -> Option<PaymentRequest> {
        self.transfer(transfer)?.payer_card.map(|card| card.0)
    }

    /// The card to attach to the payment to `recipient` that `tell_sender`
    /// does not already tell, if `attach` says so, or sharing is on where it
    /// says nothing: a fresh one, which takes
    /// introductions like the public card and names the courier the cards
    /// name now. None for an accepted contact, told or not as the user
    /// chose, and none where the card would name no courier. A contact
    /// that has not accepted yet gets a fresh card too, not this wallet's
    /// card for it: that card goes in the contact's own introduction, and a
    /// payee that added this wallet from it would take that introduction
    /// for one from the contact it added.
    async fn card_to_share(
        &mut self,
        recipient: &MailboxOpening,
        attach: Option<bool>,
    ) -> Result<Option<u32>, Error> {
        if !attach.unwrap_or(self.share_card()) || !self.can_attach_card(recipient) {
            return Ok(None);
        }
        let Some(courier) = self.card_courier() else {
            return Ok(None);
        };
        let address = self.wallet.new_address();
        let index = self.wallet.index_of_address(address).expect("just issued");
        self.wallet.contacts_mut().add_shared_card(index, courier);
        self.persist().await?;
        Ok(Some(index))
    }

    /// The card attached to the handoff of `transfer`, if any: this wallet's
    /// card given with it, naming the courier it named when it was given, so
    /// that every delivery and retry carries the same card.
    fn attached_card(&self, transfer: &Transfer) -> Result<Option<PaymentRequest>, Error> {
        let Some(index) = transfer.sender_card.filter(|_| transfer.card_shared) else {
            return Ok(None);
        };
        let Some(courier) = self.wallet.contacts().shared_courier(index) else {
            return Ok(None);
        };
        self.card_at(index, Some(courier)).map(Some)
    }

    fn now(&self) -> Option<u64> {
        self.clock.as_ref().map(|clock| clock())
    }

    /// The transfer history, oldest first.
    pub fn history(&self) -> &[Transfer] {
        self.wallet.history()
    }

    /// How this wallet's own `request` stands ([`RequestStatus`]): the
    /// coins received at its address, which a verified proof credited,
    /// and those handed over pending their sigil, from this wallet's own
    /// history, whatever was recorded of it elsewhere. A request issued
    /// again at the same address shares its payments. It goes by the
    /// address each coin pays: a coin paid to the address its note derives
    /// ([`Self::new_noted_request`]) does not count.
    pub fn request_status(&self, request: &PaymentRequest) -> RequestStatus {
        let address = request.opening.address();
        let payments: Vec<(u64, Value)> = self
            .wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received && t.counterparty == address)
            .map(|t| (t.id, t.amount))
            .collect();
        let received = Value(payments.iter().map(|(_, amount)| amount.0).sum());
        // Each coin once, under however many sigil candidates it waits.
        let pending = self.wallet.pending_at(address);
        // Nothing received is open, whatever it asks (a request for zero
        // included); otherwise paid once what it asks has come in.
        let state = match request.amount {
            _ if received.0 == 0 => RequestPaid::Open,
            Some(asked) if received.0 >= asked.0 => RequestPaid::Paid,
            None => RequestPaid::Paid,
            _ => RequestPaid::PartlyPaid,
        };
        RequestStatus {
            received,
            payments,
            pending,
            state,
        }
    }

    /// Payments handed to this wallet pending their sigil's publication,
    /// oldest first, not yet credited (see [`Incoming`]).
    pub fn incoming(&self) -> impl Iterator<Item = Incoming> + '_ {
        self.wallet.incoming().iter().map(|i| Incoming {
            code: CoinCode::new(&i.pending.coin.coin),
            nullifier: i.pending.nullifier(),
            posted_at: i.posted_at,
        })
    }

    /// The requests contacts sent this wallet that are still open, oldest
    /// first: every one, however many, from the records the keyfile keeps,
    /// whether or not a courier still holds its entries (see [`Requested`]).
    pub fn requests(&self) -> Vec<Requested> {
        self.wallet
            .contacts()
            .open_requests()
            .map(|r| Requested {
                request: r.request.0.clone(),
                posted_at: r.received_at,
                from: r.from,
                hash: r.hash,
            })
            .collect()
    }

    /// The requests this wallet sent its contacts, oldest first, with the
    /// contact each went to and how it stands.
    pub fn sent_requests(&self) -> Vec<(ContactId, &SentRequest)> {
        let mut sent: Vec<_> = self
            .wallet
            .contacts()
            .list()
            .iter()
            .flat_map(|c| c.requests.iter().map(|r| (c.id, r)))
            .collect();
        sent.sort_by_key(|(_, r)| r.created_at);
        sent
    }

    /// The requests contacts sent this wallet, one record for each request
    /// and contact, oldest first, with how each stands: open, paid,
    /// dismissed or cancelled by the contact. Every open one is kept, and
    /// the newest 100 settled. A removed contact's stay, under its id
    /// ([`crate::contacts::Contacts::is_removed`]), none of them open.
    pub fn received_requests(&self) -> &[ReceivedRequest] {
        self.wallet.contacts().received()
    }

    /// Mark the requests sent whose address was credited a coin paid. A coin
    /// still pending its sigil's publication does not count: it may yet be
    /// dropped on an expired anchor, and paid is final.
    async fn settle_paid_requests(&mut self) -> Result<(), Error> {
        let credited: Vec<Address> = self
            .wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| t.counterparty)
            .collect();
        let at = self.now().unwrap_or(0);
        if self
            .wallet
            .contacts_mut()
            .settle_paid(|address| credited.contains(&address), at)
        {
            self.persist().await?;
        }
        Ok(())
    }

    /// Whether this wallet has sent a payment to the request whose opening
    /// is `opening`: a payment to its address `b` and handoff to its mailbox.
    /// A payment to the same `b` through another mailbox does not count,
    /// since anyone can name `b` with a key of their own, and its handoff
    /// never reached this request's mailbox.
    ///
    /// A noted coin to a request that carries its payee's identity pays the
    /// address its note derives, not `b` ([`PaymentRequest::address_for`]),
    /// and counts as a payment to the request all the same: this wallet made
    /// it for that mailbox, and its handoff went there.
    pub fn has_paid(&self, opening: &MailboxOpening) -> bool {
        self.wallet
            .history()
            .iter()
            .any(|t| self.paid_to(t, opening))
    }

    /// The ids of the payments this wallet made to the signed request
    /// `request` itself, oldest first: those recorded against its hash as
    /// they were made ([`crate::contacts::Contacts::request_payments`]) and
    /// still in history, to its address and mailbox ([`Self::paid_to`]).
    /// Another payment to the same mailbox, for no request or for another
    /// one, is not among them; none for a request without a hash.
    pub fn payments_to_request(&self, request: &PaymentRequest) -> Vec<u64> {
        let Ok(hash) = request.request_hash() else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = self
            .wallet
            .contacts()
            .request_payments(&hash)
            .filter(|id| {
                self.wallet
                    .history()
                    .get(*id as usize)
                    .is_some_and(|t| self.paid_to(t, &request.opening))
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Whether `t` is a payment this wallet sent to the request whose
    /// opening is `opening` ([`Self::has_paid`]): to its address, or to the
    /// one the note it was sent with derives, with its handoff to the
    /// request's mailbox.
    pub(crate) fn paid_to(&self, t: &Transfer, opening: &MailboxOpening) -> bool {
        t.direction == Direction::Sent
            && t.recipient_opening == Some(*opening)
            && (t.counterparty == opening.address() || self.wallet.note(&t.coin).is_some())
    }

    /// Whether the receipt for the pending sigil is held: every
    /// `Published` transfer belongs to that sigil, so they are preconfirmed
    /// exactly when it is. A sigil found already in the ledger has none.
    pub fn holds_receipt(&self) -> bool {
        self.wallet.pending_receipt().is_some()
    }

    /// The block-explorer page of the DA transaction carrying a transfer's
    /// sigil: `None` until a node has located it
    /// ([`Transfer::txid`]) or without a configured explorer.
    pub fn explorer_url(&self, transfer: &Transfer) -> Option<String> {
        transfer.explorer_url(self.network.explorer.as_deref()?)
    }

    fn transfer(&self, id: u64) -> Option<Transfer> {
        self.wallet
            .history()
            .get(usize::try_from(id).ok()?)
            .cloned()
    }

    /// The sent payments the sigil `nullifier` exposes finalises.
    fn payments_under(&self, nullifier: Nullifier) -> Vec<Transfer> {
        self.wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Sent && t.nullifier == Some(nullifier))
            .cloned()
            .collect()
    }

    pub fn wallet(&self) -> &Wallet<P> {
        &self.wallet
    }

    pub fn network(&self) -> &Network {
        &self.network
    }

    /// The first receiving address.
    pub fn address(&self) -> Address {
        self.wallet.address()
    }

    /// The address at an already-issued blind index.
    pub fn address_at(&self, index: u32) -> Result<Address, Error> {
        let issued = self.wallet.addresses_issued();
        if index >= issued {
            return Err(Error::AddressNotIssued { index, issued });
        }
        Ok(self.wallet.address_at(index))
    }

    /// The opening of the first receiving address.
    pub fn opening(&self) -> MailboxOpening {
        self.wallet.opening_at(0)
    }

    /// The opening of the address at an already-issued blind index.
    pub fn opening_at(&self, index: u32) -> Result<MailboxOpening, Error> {
        self.address_at(index)?;
        Ok(self.wallet.opening_at(index))
    }

    /// Issue a fresh diversified address. The issued counter is what makes
    /// it recoverable from the seed, so it is persisted before being handed
    /// out.
    pub async fn new_address(&mut self) -> Result<Address, Error> {
        self.settle().await?;
        let address = self.wallet.new_address();
        self.persist().await?;
        Ok(address)
    }

    /// A payment request on a fresh address, naming this wallet's courier,
    /// signed by that address's mailbox key.
    pub async fn new_request(
        &mut self,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        check_amount(amount)?;
        self.new_address().await?;
        self.request_at(self.wallet.addresses_issued() - 1, amount, memo)
    }

    /// A payment request on a fresh address, as [`Self::new_request`], that
    /// opts in to note-derived coins: it carries this account's identity
    /// ([`PaymentRequest::identity`]), so a coin paid to it with a note
    /// ([`Recipient::note`]) pays the address that note derives
    /// ([`Address::of_note`]), and the address's mailbox takes such coins
    /// ([`Wallet::accept_noted_at`]). The opt-in is saved with the address,
    /// before the request is handed out. The request publishes the
    /// account's identity to whoever holds it (docs/wallet.md, Notes with
    /// coins), and is a standing one: coins paid to it this way do not
    /// count toward its status ([`Self::request_status`]).
    pub async fn new_noted_request(
        &mut self,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        check_amount(amount)?;
        self.settle().await?;
        let before = self.wallet.clone();
        self.wallet.new_address();
        let index = self.wallet.addresses_issued() - 1;
        self.wallet.accept_noted_at(index)?;
        self.persist_or_restore(before).await?;
        Ok(self.wallet.signed_noted_request(
            self.network.chain,
            index,
            self.network.courier.clone(),
            amount,
            memo,
        )?)
    }

    /// Let the mailbox of the already-issued address at `index` take
    /// note-derived coins ([`Wallet::accept_noted_at`]), saved before this
    /// returns, as [`Self::new_noted_request`] opts in a fresh one; nothing
    /// changes, and nothing is saved, if it already does.
    pub async fn accept_noted_at(&mut self, index: u32) -> Result<(), Error> {
        self.address_at(index)?;
        if self.wallet.accepts_noted_at(index) {
            return Ok(());
        }
        self.settle().await?;
        let before = self.wallet.clone();
        self.wallet.accept_noted_at(index)?;
        self.persist_or_restore(before).await
    }

    /// A payment request on the already-issued address at `index`, as
    /// [`Self::request_at`], that carries this account's identity
    /// ([`Wallet::signed_noted_request`]): the address's mailbox must take
    /// note-derived coins ([`Self::accept_noted_at`]).
    pub fn noted_request_at(
        &self,
        index: u32,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        self.address_at(index)?;
        Ok(self.wallet.signed_noted_request(
            self.network.chain,
            index,
            self.network.courier.clone(),
            amount,
            memo,
        )?)
    }

    /// A payment request on the already-issued address at `index`, naming
    /// this wallet's courier, signed by that address's mailbox key. It is never
    /// a contact card, which is marked as one (see `card_at`).
    pub fn request_at(
        &self,
        index: u32,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        self.address_at(index)?;
        Ok(self.wallet.signed_request(
            self.network.chain,
            index,
            self.network.courier.clone(),
            amount,
            memo,
        )?)
    }

    /// `request`, one of this wallet's own, with every term it now carries
    /// signed again under a fresh nonce by its address's mailbox key
    /// ([`Wallet::sign_request`]): a card stays a card.
    pub fn resign(&self, request: &PaymentRequest) -> Result<PaymentRequest, Error> {
        request.check_scope(self.network.chain, self.network.id())?;
        let index = self
            .wallet
            .index_of_mailbox(request.mailbox())
            .ok_or(Error::NotOurAddress)?;
        Ok(self.wallet.sign_request(index, request.clone())?)
    }

    /// Name another courier as this wallet's, or none: new payment requests
    /// name it, and [`Self::receive`] from [`Origin::Courier`] pulls from it.
    /// A request issued before keeps the courier it named, so a payment to
    /// it is delivered there. With none, a request names no courier and its
    /// payer hands the proof over itself.
    pub fn set_courier(&mut self, courier: Option<String>) -> Result<(), Error> {
        if let Some(courier) = &courier {
            check_courier_url(courier)?;
        }
        self.network.courier = courier;
        Ok(())
    }

    /// Collect every issued address's mail at these couriers too, whatever
    /// else it is collected at, on each pull. Unlike [`Self::set_courier`]
    /// this changes no card or request, so a caller sweeping several couriers
    /// names none of them in what the wallet sends meanwhile. Not a courier
    /// URL a request could name: skipped. Kept for the session only.
    pub fn set_collect_couriers(&mut self, couriers: Vec<String>) {
        self.collect_couriers = couriers
            .into_iter()
            .filter(|courier| is_courier_url(courier))
            .collect();
    }

    /// Read what a payer was given to pay: a request for this wallet's
    /// network, its signature checked.
    pub fn parse_request(&self, s: &str) -> Result<PaymentRequest, Error> {
        Ok(PaymentRequest::parse(
            s,
            self.network.chain,
            self.network.id(),
        )?)
    }

    fn check_request(&self, request: &PaymentRequest) -> Result<(), Error> {
        Ok(request.verify_for(self.network.chain, self.network.id())?)
    }

    pub fn balance(&self) -> Value {
        self.wallet.balance()
    }

    /// The balance the committed keyfile holds, the one storage holds: as of
    /// the last save that succeeded, the keyfile opened, or the one read back
    /// after a save that failed, never a change only memory has. `None` while
    /// nothing is known committed (storage could not be read back after a
    /// save that failed), until a save succeeds. An operation can commit a
    /// change and still return an error (a pull that credits a coin and then
    /// cannot fetch a later entry), or commit one while others wait (a publish
    /// while a ratchet is pending), so a caller keeping a copy reads this
    /// after every operation that can save, whatever it returned.
    pub fn committed_balance(&self) -> Option<Value> {
        self.committed.as_ref().map(|committed| committed.balance)
    }

    /// Whether a finalisation awaits its ratchet — every transition on the
    /// account is refused meanwhile.
    pub fn ratchet_pending(&self) -> bool {
        self.wallet.ratchet_pending()
    }

    /// The public nullifier of the saved pending sigil, including a
    /// publication that finalises no outgoing transfers.
    pub fn pending_nullifier(&self) -> Option<Nullifier> {
        self.wallet.pending_sigil().map(|sigil| sigil.nullifier())
    }

    /// Pay `amount` to the [`Gift`] account as an ordinary payment, its proof
    /// going to `courier`, where the gift account pulls it from (the courier
    /// the recipient's app opens the gift at, which may not be this
    /// wallet's own); as [`Self::pay`] does for `timeout`: with a zero timeout the payment
    /// is published and left to this wallet's ratchet and delivery. The
    /// caller makes the gift ([`Gift::generate`]) and keeps it first: a
    /// payment that fails after it was made still belongs to that account.
    pub async fn give<S, F>(
        &mut self,
        gift: &Gift,
        courier: String,
        amount: Value,
        timeout: Duration,
        sleep: S,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        // The request derives the gift's keys without proving its genesis,
        // and checks they name the gift's address before signing: this
        // wallet's prover is asked for nothing but its own payment.
        let recipient = Recipient {
            to: gift.request(&self.network, Some(courier))?,
            amount: Some(amount),
            destination: None,
            tell_sender: false,
            intent: None,
            // A gift carries no card: whoever opens it is no payee who
            // could add this wallet as a contact.
            attach_card: Some(false),
            expect: None,
            require_unpaid: false,
            listed: None,
            note: None,
        };
        self.pay(vec![recipient], timeout, sleep).await
    }

    /// The service for the account `gift` names, kept in `storage`: the
    /// account saved there when there is one, else a new one. Keep `storage`
    /// until [`Self::sweep`] reports the gift delivered, so a sweep cut
    /// short is finished by the same signed state and never signed twice.
    pub async fn open_gift_with_prover(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        gift: &Gift,
        prover: P,
    ) -> Result<Self, Error> {
        let load = prover.clone();
        Self::open_gift_loaded(network, transport, storage, gift, prover, |bytes| {
            Wallet::from_keyfile_with_prover(bytes, load)
        })
        .await
    }

    async fn open_gift_loaded(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        gift: &Gift,
        prover: P,
        load: impl FnOnce(&[u8]) -> Result<Wallet<P>, WalletError>,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        network.require_identity()?;
        // The secret must name this gift's address before storage is read;
        // the configured prover proves a genesis only for a new account.
        gift.keys(&network)?;
        if let Some(bytes) = storage.load().await? {
            let wallet = load(&bytes)?;
            if wallet.address() == gift.address {
                network.check(&wallet)?;
                return Ok(Self::new(wallet, network, transport, storage));
            }
            return Err(Error::WalletExists(storage.describe()));
        }
        let derived = gift.checked_wallet(&network, prover)?;
        // Refuse what the same settings would refuse to reopen, before
        // anything is saved.
        network.check(&derived)?;
        let mut service = Self::new(derived, network, transport, storage);
        service.persist().await?;
        Ok(service)
    }

    /// Where `gift` stands, from the ledger and the courier alone: no account
    /// is made and nothing is stored. [`GiftStatus::Claimed`] when the
    /// account's first nullifier is in the ledger, as the pinned validator
    /// attests; else [`GiftStatus::Ready`] when the gift's coin is in the
    /// courier's mailbox at its address, as a coin proof or as a pending coin
    /// whose sigil the ledger holds on the same attested evidence (one not
    /// landed yet cannot be swept); else [`GiftStatus::NotReady`]. The
    /// amount is what that entry states: it is verified only by the sweep,
    /// and anyone who can post to the mailbox can name another.
    /// Unrecognizable mailbox entries are skipped, as in a courier pull;
    /// HTTP, transport and proof-service failures remain errors to ask again.
    /// Mailbox entries are decoded as `prover`'s handoffs.
    pub async fn gift_status_with_prover(
        network: &Network,
        transport: SharedTransport,
        gift: &Gift,
        _prover: P,
    ) -> Result<GiftStatus, Error> {
        // Keys alone: no account is made, so the prover proves nothing here;
        // it names only the handoff type the mailbox is decoded as.
        let keys = gift.keys(network)?;
        let proofs = Self::proofs_for(network, &transport)?;
        if let Some(proofs) = &proofs
            && Self::account_key_published(proofs, keys.first_nullifier(), keys.anchor()).await?
        {
            return Ok(GiftStatus::Claimed);
        }
        let url = network.courier.clone().ok_or(Error::MissingConfig(
            "courier is required to look for a gift's coin proof",
        ))?;
        let client = CourierClient::with_transport(&url, transport, network.chain.hrp())?
            .with_clock(default_clock(), Arc::default());
        let mailbox = Mailbox {
            opening: keys.opening_at(0),
            key: keys.mailbox_key(0),
        };
        let entries = match client.list(std::slice::from_ref(&mailbox)).await {
            (mut lists, None) => lists.remove(0),
            (_, Some(e)) => return Err(e.into()),
        };
        for entry in entries {
            // Courier mailboxes accept opaque posts. One entry that does not
            // open must not hide a readable gift later in the mailbox.
            let Some(envelope) = client.fetch(&mailbox, &entry.id).await? else {
                continue;
            };
            let message: Option<CourierMessage<P>> = open_message_for(
                network.chain.hrp(),
                &mailbox.opening,
                &mailbox.key,
                None,
                &envelope,
            );
            let Some(
                CourierMessage::Handoff { handoff }
                | CourierMessage::AttributedHandoff { handoff, .. },
            ) = message
            else {
                continue;
            };
            match handoff {
                CoinHandoff::Coin(proof) if proof.coin.recipient == gift.address => {
                    return Ok(GiftStatus::Ready {
                        amount: proof.coin.amount,
                    });
                }
                CoinHandoff::Pending(pending) if pending.coin.coin.recipient == gift.address => {
                    if let Some(proofs) = &proofs
                        && let PrepareStatement::Sigil {
                            entry,
                            sigil_anchor,
                            ..
                        } = pending.coin.prepared.statement
                        && proofs
                            .locate(&pending.nullifier(), &entry, &sigil_anchor)
                            .await?
                            .settled()?
                            .is_some()
                    {
                        return Ok(GiftStatus::Ready {
                            amount: pending.coin.coin.amount,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(GiftStatus::NotReady)
    }

    /// Prepare a gift sweep without holding the receiving wallet's lock.
    /// Returns `None` after a signature or settled payment was saved, when
    /// its original destination is already committed and [`Self::sweep`]
    /// can finish it. The gift's own lock must cover preparation, signing
    /// and completion so no other attempt changes its saved account.
    pub async fn prepare_gift_sweep(mut self) -> Result<Option<PreparedGiftSweep<P>>, Error> {
        if self.wallet.ratchet_pending() {
            return Ok(None);
        }
        let recipient = self
            .wallet
            .unconfirmed_payments()
            .next()
            .map(|payment| payment.counterparty);
        if recipient.is_none() {
            if self
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent)
            {
                return Ok(None);
            }
            self.receive_gift().await?;
        } else {
            self.check_gift_unswept().await?;
        }
        self.checked_publisher().await?;
        self.prepare_publication().await?;
        Ok(Some(PreparedGiftSweep {
            service: self,
            recipient,
        }))
    }

    async fn check_gift_unswept(&self) -> Result<(), Error> {
        // The account's first nullifier in the ledger means another copy
        // of the account swept the gift: nothing this copy signs can publish.
        if let Some(proofs) = self.proofs()?
            && Self::account_key_published(
                &proofs,
                self.wallet.next_nullifier(),
                self.wallet.anchor(),
            )
            .await?
        {
            return Err(Error::AlreadySwept);
        }
        Ok(())
    }

    async fn receive_gift(&mut self) -> Result<(), Error> {
        self.check_gift_unswept().await?;
        // Boxed: a receive's state is large, and unboxed it would sit in the
        // sweep's future, which a test holds on its thread's stack.
        Box::pin(self.receive(Origin::Courier)).await?;
        if self.wallet.balance() == Value::default() {
            return Err(Error::NothingToSweep);
        }
        Ok(())
    }

    /// Sweep this gift account (from [`Self::open_gift`]) into the wallet
    /// `to` names: pull the gift's proof from the courier, then pay the whole
    /// balance to `to` as an ordinary payment, which needs the publisher and
    /// lands as a sigil. `to` must name a courier, which the receiving wallet
    /// then pulls from. Called again after an interrupted sweep, it finishes
    /// the payment already made, whatever stage it stopped at, instead of
    /// paying again. An account that never signed but whose first nullifier is
    /// in the ledger, as an inclusion proof the pinned validator attests
    /// shows, was swept by another copy of it: [`Error::AlreadySwept`]. Any
    /// proof that is missing, invalid or unattested is an ordinary error, to
    /// try again: the account's state is kept. A copy that already signed also
    /// reports `AlreadySwept` once publication verifies that another sigil
    /// spent its key. An unconfirmed publisher conflict is not that evidence.
    pub async fn sweep<S, F>(
        &mut self,
        to: &PaymentRequest,
        timeout: Duration,
        sleep: S,
    ) -> Result<Swept, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        // Boxed: a sweep's state is large, and unboxed it would sit in every
        // caller's future, which a test holds on its thread's stack.
        Box::pin(self.sweep_with(Some(to), timeout, sleep, true)).await
    }

    /// Finish a sweep whose signature is saved, as [`Self::sweep`] does,
    /// without ever signing: for a caller that checks the destination
    /// before every signature ([`Self::prepare_gift_sweep`], then
    /// [`PreparedGiftSweep::sign`]). A sweep that holds no signature is
    /// [`Error::GiftSweepUnsigned`], and so is one whose saved signature the
    /// publisher refuses as stale: it is proven dead and dropped, as
    /// [`Self::publish`] would before signing again, and left unsigned, its
    /// payment still naming its destination, for that check.
    pub async fn resume_sweep<S, F>(&mut self, timeout: Duration, sleep: S) -> Result<Swept, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        Box::pin(self.sweep_with(None, timeout, sleep, true)).await
    }

    /// [`Self::sweep`] to `to`; with none, [`Self::resume_sweep`]. A first
    /// sweep pulls the courier only when `pull`: without it, the sweep pays
    /// what is credited already ([`Self::sweep_credited`]).
    async fn sweep_with<S, F>(
        &mut self,
        to: Option<&PaymentRequest>,
        timeout: Duration,
        mut sleep: S,
        pull: bool,
    ) -> Result<Swept, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.settle().await?;
        if let Some(request) = to {
            self.check_request(request)?;
        }
        // Both publication paths authenticate inclusion under the pinned
        // validator before reporting a different sigil under this key.
        // Generic proof failures and unconfirmed conflicts are not final.
        let sweep_error = |e| match e {
            Error::SpentByAnotherCopy | Error::Wallet(WalletError::NotOurPublication) => {
                Error::AlreadySwept
            }
            e => e,
        };
        let sent = |s: &Self| {
            s.wallet
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent)
        };
        if !sent(self) {
            if pull {
                self.receive_gift().await?;
            } else {
                self.check_gift_unswept().await?;
                if self.wallet.balance() == Value::default() {
                    return Err(Error::NothingToSweep);
                }
            }
            let Some(to) = to else {
                return Err(Error::GiftSweepUnsigned);
            };
            let amount = self.wallet.balance();
            let recipient = Recipient {
                to: to.clone(),
                amount: Some(amount),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: Some(false),
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            };
            // A sweep is resumed from the gift account's saved state, not
            // by its payment's id: its failure is the cause itself.
            let paid = self
                .pay(vec![recipient], timeout, sleep)
                .await
                .map_err(|e| match e {
                    Error::PaymentAfterSpend { cause, .. } => *cause,
                    e => e,
                })
                .map_err(sweep_error)?;
            // The coin is handed over pending as soon as the publisher holds
            // the sigil; the sweep is finished only once that sigil landed.
            return Ok(Swept {
                delivered: !self.wallet.ratchet_pending()
                    && !paid.ids.is_empty()
                    && paid
                        .ids
                        .iter()
                        .all(|id| self.transfer(*id).is_some_and(|t| t.proof_delivered)),
            });
        }
        let mut waited = Duration::ZERO;
        if self.wallet.ratchet_pending() {
            // A landed sigil remains ratchetable after its signing anchor
            // expires. Resubmitting first would get StaleAnchor, then fail
            // to prove that this already-published sigil can be abandoned.
            // Asked without replacing a dead sigil: a sweep signs only for
            // the recipient it was prepared for.
            if let RatchetOutcome::NotLanded { .. } =
                self.ratchet_once().await.map_err(sweep_error)?
            {
                // A sweep signed separately has yet to back up its sigil.
                // Only submit the saved state once it is known not to be landed.
                let _ = self.back_up().await;
                self.publish_with(to.is_some()).await.map_err(sweep_error)?;
            }
        } else if self.wallet.unconfirmed_payments().next().is_some() {
            // pay may have saved the outgoing coin but failed before signing.
            // Another copy could have spent the key in the meantime, so do
            // not infer terminality from a failed lifetime-exclusion proof.
            self.check_gift_unswept().await?;
            if to.is_none() {
                return Err(Error::GiftSweepUnsigned);
            }
            self.publish().await.map_err(sweep_error)?;
        }
        if self.wallet.ratchet_pending() {
            self.deliver_pending().await;
            self.ratchet_until(timeout, &mut waited, &mut sleep)
                .await
                .map_err(sweep_error)?;
        }
        let retry: Vec<(u64, String)> = self
            .wallet
            .history()
            .iter()
            .filter(|t| {
                t.direction == Direction::Sent
                    && t.confirmation == crate::Confirmation::Confirmed
                    && !t.proof_delivered
            })
            .filter_map(|t| Some((t.id, t.courier.clone()?)))
            .collect();
        for (id, courier) in retry {
            self.deliver(id, Destination::Courier(courier)).await?;
        }
        Ok(Swept {
            delivered: !self.wallet.ratchet_pending()
                && self
                    .wallet
                    .history()
                    .iter()
                    .filter(|t| t.direction == Direction::Sent)
                    .all(|t| t.proof_delivered),
        })
    }

    /// Credit the network's genesis deposit to this wallet, which it must
    /// pay (`docs/wallet.md`): the deposit sigil's inclusion, found by its
    /// nullifier `nf_dep(ℓ₀)` at a root the validator attests, and the
    /// one-coin deposit tree rebuilt from `deposit` prove ReceiveDeposit
    /// ([`Wallet::receive_deposit`]). [`Error::NotOnLedger`] while no proof
    /// service holds block 1 yet. Returns the new balance.
    pub async fn receive_genesis_deposit(
        &mut self,
        deposit: &GenesisDeposit,
    ) -> Result<Value, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc and validator_url are required: the genesis deposit is credited against its \
             sigil's publication",
        ))?;
        let network = self.network.id();
        let genesis = LedgerRef::genesis_of(&network);
        if self
            .wallet
            .has_received(&glass_core::claim::coin::Received::Deposit(deposit.coin(&network)).id())
        {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived).into());
        }
        let nullifier = glass_core::claim::deposit::nullifier(&genesis);
        let located = match proofs
            .publication(
                &nullifier,
                InclusionStart::After(StateRoot::of(&genesis)),
                None,
            )
            .await?
        {
            proofs::Sought::Found(located) => located,
            proofs::Sought::None => return Err(Error::NotOnLedger),
            proofs::Sought::Unknown(error) => return Err(error),
        };
        let (deposits, opening) = deposit.tree(&network);
        let coin = DepositCoin {
            ledger: genesis,
            deposits,
            coin: deposit.coin(&network),
            opening,
            inclusion: located.proof.inclusion,
        };
        let time = coin.inclusion.block.ledger();
        let (chain, _) = self.chain_to(&proofs, &time).await?;
        let before = self.wallet.clone();
        self.wallet.receive_deposit(&coin, &chain)?;
        let now = self.now();
        let id = self.wallet.last_transfer().expect("just received").id;
        self.wallet.stamp_transfer(id, now);
        self.persist_or_restore(before).await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(self.wallet.balance())
    }

    /// Credit the balance out of thin air (bootstrap — no bridge yet).
    /// Returns the new balance.
    pub async fn mint(&mut self, amount: Value) -> Result<Value, Error> {
        self.settle().await?;
        let before = self.wallet.clone();
        self.wallet.mint(amount)?;
        self.persist_or_restore(before).await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(self.wallet.balance())
    }

    /// Pay `amount` to the request `to`: the outgoing-coin transition alone,
    /// offline. The payment remembers the request's courier, where
    /// [`Self::exchange`] delivers its proof. The coin is not transferable until the state carrying it is
    /// finalised ([`Self::publish`]) and ratcheted on ([`Self::ratchet`]);
    /// any number of payments can be sent first and finalised together.
    /// Refused while a finalisation awaits its ratchet, and where the
    /// request names another amount ([`PaymentRequest::amount_to_pay`]).
    pub async fn create_outgoing_coin(
        &mut self,
        to: &PaymentRequest,
        amount: Value,
    ) -> Result<Sent, Error> {
        self.check_request(to)?;
        self.settle().await?;
        self.unmake_interrupted();
        // A request that names its amount is paid that amount, here as in
        // `pay`, whichever front end asks.
        let amount = to.amount_to_pay(Some(amount))?;
        let before = self.wallet.clone();
        let code = self.create_coin(to, None, amount, to.courier.clone(), false, None)?;
        let id = self.wallet.last_transfer().expect("just recorded").id;
        self.tombstone_paid(to, id);
        self.persist_or_restore(before).await?;
        self.forget_requests().await;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(Sent {
            code,
            nullifier: self.wallet.next_nullifier(),
            balance: self.wallet.balance(),
        })
    }

    /// The coin paying `request`, in memory only, routed as
    /// [`Self::route_coin`] routes it. It pays the request's address, or,
    /// with `note` at a request that carries its payee's identity, the
    /// address the note derives ([`PaymentRequest::address_for`]); the
    /// handoff goes to the request's mailbox either way.
    fn create_coin(
        &mut self,
        request: &PaymentRequest,
        note: Option<&[u8]>,
        amount: Value,
        courier: Option<String>,
        tell_sender: bool,
        shared_card: Option<u32>,
    ) -> Result<CoinCode, Error> {
        let coin = self.wallet.send(request.address_for(note), amount)?;
        let id = self.wallet.last_transfer().expect("just recorded").id;
        let requested = request.courier.clone();
        self.route_coin(
            id,
            request.opening,
            courier,
            requested,
            tell_sender,
            shared_card,
        );
        Ok(CoinCode::new(&coin))
    }

    /// Stamp and route the payment `id` to `to`, its proof going to
    /// `courier`; `requested` is the courier its payment request named.
    /// The payment records the contact it goes to ([`Self::payee_at`]).
    fn route_coin(
        &mut self,
        id: u64,
        to: MailboxOpening,
        courier: Option<String>,
        requested: Option<String>,
        tell_sender: bool,
        shared_card: Option<u32>,
    ) {
        let now = self.now();
        let told = tell_sender.then(|| self.sender_card(&to)).flatten();
        let card_shared = told.is_none() && shared_card.is_some();
        let sender_card = told.or(shared_card);
        let payee = self.payee_at(&to).map(|contact| contact.id);
        self.wallet.stamp_transfer(id, now);
        self.wallet
            .route_transfer(id, courier, requested, to, sender_card, card_shared, payee);
    }

    /// Pay every recipient on one sigil: the spec's payment flow end to end.
    /// An earlier finalisation still pending is ratcheted on first, and the
    /// proofs of its payments not yet handed over delivered to their
    /// couriers. Every recipient's amount and destination, and the total
    /// against the balance, are checked before any coin is made. Then one
    /// coin per recipient, sixteen to a Send ([`Wallet::send_all`]), one
    /// [`Self::publish`], and, as soon as the receipt is held, a
    /// [`Self::deliver`] per recipient of its coin pending — each payee
    /// completes its proof once the sigil lands, so the sender may go
    /// offline here. Then, given time, the account's own [`Self::ratchet`]
    /// once the sigil lands.
    ///
    /// A payment that fails before anything is signed is unmade: the wallet
    /// is as it was, and the payment can be made again. With a zero timeout
    /// it is kept instead, for the caller's background publishing. One that
    /// fails with its coins in the wallet, signed or not, fails with
    /// [`Error::PaymentAfterSpend`] naming them, and must not be repeated:
    /// [`Self::publish`] sends its sigil, again if need be. With time to wait
    /// (`timeout`), an earlier sigil the publisher never confirmed taking is
    /// sent again before the wait for it to land.
    ///
    /// The ledger is asked at most until `timeout`, `sleep`ing between asks;
    /// the caller supplies `sleep`, since the SDK has no timer of its own on
    /// every platform. A ratchet already under way finishes even past the
    /// timeout. A zero timeout publishes, hands over and returns, including
    /// earlier payments ratcheted on by this call. Background callers that
    /// must defer every upload can use [`Self::pay_deferred`].
    pub async fn pay<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        sleep: S,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.pay_inner(recipients, timeout, sleep, true, None).await
    }

    /// The failure `cause` of a payment whose coins are `ids`: named with
    /// them while the wallet holds them, and as it is once they are unmade.
    fn payment_error(&self, ids: &[u64], cause: Error) -> Error {
        if ids.iter().any(|id| self.transfer(*id).is_some()) {
            Error::PaymentAfterSpend {
                ids: ids.to_vec(),
                cause: Box::new(cause),
            }
        } else {
            cause
        }
    }

    /// Publish new payments with no wait and no proof uploads, including for
    /// earlier payments ratcheted on by this call. The caller must arrange
    /// background delivery with [`Self::deliver_shared`] after releasing its
    /// wallet lock. Pending handoffs are deferred too: this path performs no
    /// courier uploads while the caller holds its wallet lock. As for any
    /// zero-timeout payment, coins whose publishing fails stay in the
    /// wallet, whether or not a sigil was signed: the failure names them
    /// ([`Error::PaymentAfterSpend`]), and the caller's background work
    /// calls [`Self::publish`].
    pub async fn pay_deferred(&mut self, recipients: Vec<Recipient>) -> Result<Paid, Error> {
        self.pay_inner(recipients, Duration::ZERO, |_| async {}, false, None)
            .await
    }

    /// [`Self::pay`], or [`Self::pay_deferred`] with no `allow_uploads`;
    /// When present, `tips` supplies the metadata for each recipient in
    /// order. It is saved with the coins, including any escrow records.
    ///
    /// A payment is recorded as under way with the save that holds its coins,
    /// and the record dropped once the attempt has returned, whatever it
    /// returned ([`crate::wallet::PaymentAttempt`]). A record still there when
    /// the next `pay` starts is of one that never returned, and nobody was
    /// told how its payment stood: if it signed nothing its coins are unmade,
    /// as [`Self::open`] does, and this payment goes ahead; if it signed, the
    /// payment stands and this one is refused, once, naming it
    /// ([`Error::PaymentInterrupted`]).
    ///
    /// A deferred payment records nothing: its caller keeps its own record
    /// of each payment against the wallet's history, and publishes whatever
    /// coins it finds there after a restart.
    async fn pay_inner<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        sleep: S,
        allow_uploads: bool,
        tips: Option<&[Tipping<'_, P>]>,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.pay_recording(recipients, timeout, sleep, allow_uploads, tips, |_| {})
            .await
    }

    /// [`Self::pay_inner`], with `record` run, once the payment attempt has
    /// returned, on the wallet that the save dropping the record of it under
    /// way writes: what `record` changes is in storage with that save, and in
    /// the running wallet only once that save succeeded. A caller that stops
    /// waiting during it, or a crash, never leaves the payment made in
    /// storage without it, and a save that fails leaves the running wallet
    /// without it too. With no record under way to drop (the payment made
    /// nothing to save), `record` is not run.
    async fn pay_recording<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        sleep: S,
        allow_uploads: bool,
        tips: Option<&[Tipping<'_, P>]>,
        record: impl FnOnce(&mut Wallet<P>),
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let intents: Vec<&String> = recipients
            .iter()
            .filter_map(|r| r.intent.as_ref())
            .collect();
        if intents.iter().enumerate().any(|(i, id)| {
            id.is_empty() || id.len() > crate::wallet::INTENT_ID_BYTES || intents[..i].contains(id)
        }) {
            return Err(Error::InvalidIntent);
        }
        // A note goes only in an anonymous courier handoff with no card,
        // judged by what the payment would disclose: a reviewed disclosure
        // (`expect`) stands in for `tell_sender` and `attach_card`
        // ([`Self::apply_disclosure`]). One that would tell the sender or
        // carry a card, reviewed or asked for, is refused whole, before
        // anything is made, never carried out without it; the sharing
        // setting alone (`attach_card: None`) gives a noted payment none.
        if recipients.iter().any(|r| {
            let (tells, card) = match r.expect {
                Some(Disclosure { tell, attach_card }) => (tell.is_some(), attach_card),
                None => (r.tell_sender, r.attach_card == Some(true)),
            };
            r.note.as_ref().is_some_and(|note| {
                note.len() > crate::message::MAX_NOTE_BYTES
                    || tells
                    || card
                    || r.destination
                        .as_ref()
                        .is_some_and(|d| !matches!(d, Destination::Courier(_)))
            })
        }) {
            return Err(Error::InvalidNote);
        }
        self.settle().await?;
        let unmade = self.unmake_interrupted();
        let mut paid_intents = Vec::new();
        let mut paid_ids: Vec<u64> = Vec::new();
        for id in &intents {
            if let Some(paid) = self.wallet.intent_payment(id) {
                paid_intents.push((*id).clone());
                paid_ids.push(paid);
            }
        }
        if !paid_intents.is_empty() {
            // The caller now knows how an interrupted payment under these
            // intents stands: it is not named to the next `pay` as well.
            if self
                .wallet
                .interrupted_payment()
                .is_some_and(|ids| ids.iter().all(|id| paid_ids.contains(id)))
            {
                // Told now either way: if the save fails, or the caller
                // stops waiting during it, the record stays, and the next
                // call is refused once more, making nothing.
                let _ = self.drop_payment_record().await;
            }
            paid_ids.sort_unstable();
            return Err(Error::IntentPaid {
                intents: paid_intents,
                ids: paid_ids,
            });
        }
        if !unmade && let Some(ids) = self.wallet.interrupted_payment().map(<[u64]>::to_vec) {
            self.refuse_interrupted().await;
            return Err(Error::PaymentInterrupted { ids });
        }
        let active = ActivePayment::start(self);
        // Boxed: the attempt's state is large, and unboxed it would sit in
        // every caller's future, which a test holds on its thread's stack.
        let paid = Box::pin(
            active
                .0
                .pay_attempt(recipients, timeout, sleep, allow_uploads, tips),
        )
        .await;
        match active.0.drop_payment_record_with(record).await {
            // Nothing is awaited between that save and the return: a caller
            // stopped there would hold no record of the payment and no
            // answer, and a repeat would pay again. The courier entries of
            // the requests paid are deleted by the next pull instead, with
            // those of every record settled since ([`Self::forget_requests`]).
            Ok(_) => {}
            Err(_) => return Err(Error::PaymentOutcomeUncertain),
        }
        paid
    }

    /// Drop the record of an earlier `pay` or `withdraw` that never
    /// returned after it signed, as this call refuses, once, naming it. The
    /// refusal stands whatever the save does: it made nothing, and the
    /// earlier payments stand. A save that fails leaves the record here as
    /// in storage ([`Self::persist_or_restore`]), and the next call is
    /// refused once more.
    async fn refuse_interrupted(&mut self) {
        let _ = self.drop_payment_record().await;
    }

    /// Save the wallet without the record of the payment under way
    /// ([`Wallet::end_payment`]), and drop it from the running wallet only
    /// once storage is known to hold that save. Until then the running
    /// wallet keeps the record: a caller that stops waiting during the save
    /// leaves it for [`ActivePayment`] and the next call to act on, as a
    /// reopened wallet would, and a refusal not yet answered is made again.
    ///
    /// `Ok(true)` when the record was dropped, `Ok(false)` with none to
    /// drop. A save that reports failure is never taken for a durable one,
    /// even if storage then reads back what it wrote: a keyfile renamed into
    /// place before its directory was synced reads back new and may come
    /// back old after a power loss. The record stays, and the error says
    /// whether storage was read back holding something else (the earlier
    /// keyfile, with the record), as against unreadable or holding the
    /// unconfirmed save.
    async fn drop_payment_record(&mut self) -> Result<bool, bool> {
        self.drop_payment_record_with(|_| {}).await
    }

    /// [`Self::drop_payment_record`], with `record` applied to the wallet the
    /// save writes ([`Self::pay_recording`]).
    async fn drop_payment_record_with(
        &mut self,
        record: impl FnOnce(&mut Wallet<P>),
    ) -> Result<bool, bool> {
        if self.wallet.interrupted_payment().is_none() {
            return Ok(false);
        }
        let mut cleared = self.wallet.clone();
        record(&mut cleared);
        cleared.end_payment();
        cleared.count_revision();
        let keyfile = cleared.to_keyfile();
        if self.save_snapshot(&keyfile).await.is_err() {
            return Err(matches!(
                self.storage.load().await,
                Ok(Some(stored)) if stored != keyfile
            ));
        }
        self.wallet = cleared;
        Ok(true)
    }

    /// Land the account's pending sigil before a new payment, as [`Self::pay`]
    /// does: with time to wait, a sigil the publisher never confirmed taking
    /// is sent again once it is seen not to have landed, one that can no
    /// longer land is replaced, and the ratchet is then waited on until
    /// `timeout`. The ratchet it lands, or why the sigil is still pending.
    async fn land_earlier<S, F>(
        &mut self,
        timeout: Duration,
        waited: &mut Duration,
        sleep: &mut S,
    ) -> Result<Ratcheted, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        // A sigil the publisher never confirmed taking may not be with
        // it: waiting on the ratchet alone could then wait for ever,
        // since only `publish` sends it again. So a caller with time to
        // wait has it sent again first, once it is seen not to have
        // landed (a landed sigil is ratcheted on, not resent: its anchor
        // may have gone stale since). A caller with no time to wait runs
        // its own background publishing. With a receipt held nothing is
        // resent, but the ratchet is still asked first: it replaces a
        // sigil that can no longer land, which the wait below does not.
        let mut resend_failed = None;
        let landed = if !timeout.is_zero() {
            let unconfirmed = !self.holds_receipt();
            match self.ratchet().await {
                Ok(RatchetOutcome::Landed(ratcheted)) => Some(ratcheted),
                // Signed again and submitted just now.
                Ok(RatchetOutcome::Replaced { .. }) => None,
                Ok(RatchetOutcome::NotLanded { .. }) => {
                    if unconfirmed {
                        resend_failed = self.publish().await.err();
                    }
                    None
                }
                Err(Error::Unattested) => None,
                // Whether it landed is unknown while the services that
                // could say are out. Sending the same signed sigil again
                // needs no proof and loses nothing if it did land: the
                // publisher says so, and only then is a proof required.
                Err(e) if proofs::is_out(&e) => {
                    if unconfirmed {
                        resend_failed = self.publish().await.err();
                    }
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let earlier = match landed {
            Some(ratcheted) => Some(ratcheted),
            None => self.ratchet_until(timeout, waited, sleep).await?,
        };
        earlier.ok_or_else(|| {
            // Why it could not be sent again says more than that it has
            // not landed.
            resend_failed.unwrap_or(WalletError::PublicationPending.into())
        })
    }

    /// Hand over the completed proof of each payment `ratcheted` landed whose
    /// proof is not yet with its courier, even if its pending handoff was
    /// delivered: what `pay` does for an earlier payment it lands first.
    async fn deliver_landed(
        &mut self,
        ratcheted: &Ratcheted,
    ) -> Vec<(u64, Result<Delivered, Error>)> {
        let mut deliveries = Vec::new();
        for transfer in &ratcheted.confirmed {
            if let (false, Some(courier)) = (transfer.proof_delivered, transfer.courier.clone()) {
                let delivered = self
                    .deliver(transfer.id, Destination::Courier(courier))
                    .await;
                deliveries.push((transfer.id, delivered));
            }
        }
        deliveries
    }

    async fn pay_attempt<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        mut sleep: S,
        allow_uploads: bool,
        tips: Option<&[Tipping<'_, P>]>,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let mut waited = Duration::ZERO;
        let mut recipients = recipients;
        for (index, recipient) in recipients.iter_mut().enumerate() {
            self.check_request(&recipient.to)?;
            self.apply_disclosure(index, recipient)?;
        }
        // A request paid from where it was listed as open must still be
        // open, and paid once.
        // A request paid from its listing (`listed`) is one listed as open:
        // the same check, whether or not the caller also asked for it.
        let unpaid = |r: &Recipient| r.require_unpaid || r.listed.is_some();
        if recipients.iter().any(unpaid) {
            let hashes = recipients
                .iter()
                .map(|r| r.to.request_hash())
                .collect::<Result<Vec<_>, _>>()?;
            for (recipient, hash) in recipients.iter().zip(&hashes) {
                if unpaid(recipient)
                    && (self.wallet.contacts().is_dismissed(hash)
                        || hashes.iter().filter(|other| *other == hash).count() > 1)
                {
                    return Err(Error::RequestAlreadySettled);
                }
            }
        }
        for recipient in &recipients {
            if let Some(listed) = &recipient.listed
                && !self.still_listed(listed, &recipient.to)?
            {
                return Err(Error::RequestAlreadySettled);
            }
        }
        let mut deliveries = Vec::new();
        if self.wallet.ratchet_pending() {
            let earlier = self.land_earlier(timeout, &mut waited, &mut sleep).await?;
            // Deferred callers leave every upload to shared delivery.
            if allow_uploads {
                deliveries = self.deliver_landed(&earlier).await;
            }
        }

        let mut planned = Vec::with_capacity(recipients.len());
        let mut total = Value::default();
        for recipient in &recipients {
            let amount = recipient.to.amount_to_pay(recipient.amount)?;
            let destination = match (&recipient.destination, &recipient.to.courier) {
                (Some(Destination::Courier(given)), Some(requested)) if given != requested => {
                    return Err(Error::CourierMismatch {
                        requested: requested.clone(),
                        given: given.clone(),
                    });
                }
                (Some(destination), _) => destination.clone(),
                (None, Some(courier)) => Destination::Courier(courier.clone()),
                (None, None) => return Err(Error::NoDestination),
            };
            total = total
                .checked_add(amount)
                .ok_or(Error::Balance(BalanceError::Overflow))?;
            planned.push((amount, destination));
        }
        if total > self.wallet.balance() {
            return Err(Error::Balance(BalanceError::InsufficientBalance));
        }

        // Cards to attach are issued before the snapshot, so a payment unmade
        // does not unissue a card a payee may already hold.
        let mut cards = Vec::with_capacity(recipients.len());
        for recipient in &recipients {
            let told = recipient.tell_sender && self.sender_card(&recipient.to.opening).is_some();
            // A note goes to a service, which has no use for the card.
            cards.push(if told || recipient.note.is_some() {
                None
            } else {
                self.card_to_share(&recipient.to.opening, recipient.attach_card)
                    .await?
            });
        }
        let snapshot = self.wallet.clone();
        // One payment a slot, sixteen a Send. A noted coin to a request that
        // carries its payee's identity pays the address the note derives;
        // its handoff still goes to the request's mailbox.
        let payments: Vec<(Address, Value)> = recipients
            .iter()
            .zip(&planned)
            .map(|(recipient, (amount, _))| {
                (recipient.to.address_for(recipient.note.as_deref()), *amount)
            })
            .collect();
        let first = self.wallet.history().len() as u64;
        if let Err(e) = self.wallet.send_all(&payments) {
            self.wallet = snapshot;
            return Err(e.into());
        }
        let mut ids = Vec::with_capacity(planned.len());
        for (id, ((recipient, (_, destination)), card)) in
            (first..).zip(recipients.iter().zip(&planned).zip(cards))
        {
            let courier = match destination {
                Destination::Courier(url) => Some(url.clone()),
                _ => None,
            };
            self.route_coin(
                id,
                recipient.to.opening,
                courier,
                recipient.to.courier.clone(),
                recipient.tell_sender,
                card,
            );
            self.wallet.intend_transfer(id, recipient.intent.clone());
            if let Some(note) = &recipient.note {
                let coin = self.wallet.history()[id as usize].coin;
                self.wallet.keep_note(coin, note.clone());
            }
            self.tombstone_paid(&recipient.to, id);
            if let Some(tips) = tips {
                let tip = &tips[(id - first) as usize];
                self.wallet.tip_transfer(id, tip.handle, tip.batch);
                if !tip.apply(&mut self.wallet) {
                    self.wallet = snapshot;
                    return Err(Error::EscrowsFull);
                }
            }
            ids.push(id);
        }
        // Saved with the coins: a process stopped from here on leaves the
        // record of them for the next open.
        if allow_uploads {
            self.wallet.begin_payment(&snapshot);
        }
        // From the save on the payments are in this wallet, unless they are
        // unmade below: every failure that leaves them there names them
        // (`PaymentAfterSpend`), so a caller can tell an attempt to repeat
        // from one that must not be.
        if let Err(e) = self.persist_or_restore(snapshot.clone()).await {
            return Err(self.payment_error(&ids, e));
        }
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        // The requests paid stay listed, and on the courier, until the
        // payment can no longer be unmade.
        let published = loop {
            // Not `publish`, which would unmake these coins as interrupted.
            match self.publish_with(true).await {
                Ok(published) => break published,
                // Backlogged, the key landed and the vRPC does not serve its
                // publication yet, or the validator is behind the root a
                // proof names: nothing is wrong with the payment, and it is
                // tried again after a pause.
                Err(Error::PublisherBacklogged | Error::NotOnLedger | Error::Unattested)
                    if waited < timeout =>
                {
                    let step = self.poll().min(timeout - waited);
                    sleep(step).await;
                    waited += step;
                }
                Err(cause) => {
                    // Nothing was signed, so nothing binds the account to
                    // these coins: they are unmade, and the caller may pay
                    // again. Left in the wallet they would be paid by its
                    // next sigil together with the retry's. A caller with
                    // no time to wait keeps them: its background work
                    // publishes what a failed attempt left, and it is told
                    // which they are.
                    if !timeout.is_zero() && !self.wallet.ratchet_pending() {
                        let made = std::mem::replace(&mut self.wallet, snapshot);
                        // Saved as a later revision than the one that holds
                        // the coins.
                        while self.wallet.revision() < made.revision() {
                            self.wallet.count_revision();
                        }
                        self.wallet.count_revision();
                        let keyfile = self.wallet.to_keyfile();
                        // The coins count as unmade only when storage is
                        // known to hold the wallet without them: the save
                        // went through, or it failed and storage read back
                        // holds exactly that, which is then what a backup
                        // uploads ([`Self::save_bytes`]). A failed save with
                        // anything else there, or with storage unreadable,
                        // may have left the coins for a reload to find, so
                        // they stay here too and the failure names them.
                        let unmade = self.save_snapshot(&keyfile).await.is_ok()
                            || self.committed_as(&keyfile).is_some();
                        if unmade {
                            self.emit(Event::BalanceUpdate(self.wallet.balance()));
                            return Err(cause);
                        }
                        self.wallet = made;
                    }
                    if !allow_uploads {
                        self.forget_requests().await;
                    }
                    return Err(self.payment_error(&ids, cause));
                }
            }
        };
        self.forget_requests().await;

        // The receipt is held: every payee can be handed its coin pending,
        // and complete the proof itself once the sigil lands. A sigil found
        // already in the ledger has no receipt; its coins are handed over
        // proven, after the ratchet below, or by a later `deliver`.
        if allow_uploads && self.holds_receipt() {
            for (id, (_, destination)) in ids.iter().zip(&planned) {
                if destination == &Destination::Manual {
                    continue;
                }
                let delivered = self.deliver(*id, destination.clone()).await;
                deliveries.push((*id, delivered));
            }
            // Payments of a replaced sigil, re-prepared under this one, go
            // to their couriers again.
            self.deliver_pending().await;
        }

        let ratcheted = if timeout.is_zero() {
            None
        } else {
            match self.ratchet_until(timeout, &mut waited, &mut sleep).await {
                Ok(ratcheted) => ratcheted,
                Err(e) => return Err(self.payment_error(&ids, e)),
            }
        };
        if allow_uploads && ratcheted.is_some() {
            for (id, (_, destination)) in ids.iter().zip(planned) {
                if destination == Destination::Manual {
                    continue;
                }
                if self.transfer(*id).is_some_and(|t| {
                    !t.proof_delivered
                        && (t.status != Status::Delivered
                            || matches!(destination, Destination::Courier(_)))
                }) {
                    let delivered = self.deliver(*id, destination).await;
                    deliveries.push((*id, delivered));
                }
            }
        }
        Ok(Paid {
            ids,
            published,
            ratcheted,
            deliveries,
        })
    }

    /// Withdraw `amount` to the L1 output script `script`: the spec's
    /// withdrawal flow. The bridge's policy is fetched and the script and
    /// amount checked against it before any coin is made, since a coin to a
    /// script the bridge does not pay is spent and unpayable. Then one coin
    /// to a fresh withdrawal commitment, one [`Self::publish`], and the
    /// claim — the coin's handoff plus the opening — handed to the bridge as
    /// soon as the receipt is held, so the wallet may go offline; the bridge
    /// completes the proof itself once the sigil lands and records the
    /// payout once its block has depth. The sigil is then awaited up to
    /// `timeout` and ratcheted on, as [`Self::pay`] does; a claim not yet
    /// acknowledged is made again with the proof.
    ///
    /// A script this wallet has already withdrawn to is refused
    /// ([`Error::WithdrawalScriptReused`]) before any coin is made: a payout
    /// is public on L1, so the spec has the wallet never reuse one.
    ///
    /// Needs `withdraw` in the [`Network`], and a bridge there whose status
    /// names both its key and a Lightning payout service. The key is kept
    /// with the withdrawal before the coin is made
    /// ([`Withdrawal::bridge_key`]). An earlier finalisation still pending
    /// is ratcheted on first.
    pub async fn withdraw<S, F>(
        &mut self,
        script: Vec<u8>,
        amount: Value,
        timeout: Duration,
        sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.withdraw_with(script, amount, None, timeout, sleep)
            .await
    }

    /// The bridge's post gate, if it has one: a coin it holds no claim for
    /// then needs a withdrawal token.
    pub async fn withdrawal_gate(&self) -> Result<Option<Gate>, Error> {
        Ok(self.bridge_status().await?.gate)
    }

    /// What the bridge at `withdraw` says: its key, the Lightning payout
    /// service it names, its policy, depth and post gate. All of it is
    /// unsigned and relies on the configured endpoint's transport. An answer
    /// without the key or without the payout service is refused
    /// ([`bridge::ClientError::Incomplete`]): withdrawing offers both or
    /// neither.
    pub async fn bridge_status(&self) -> Result<bridge::BridgeStatus, Error> {
        Ok(self.withdraw_client()?.status().await?)
    }

    /// The word this wallet's post for `gate` must carry.
    pub fn withdrawal_post_code(&self, gate: &Gate) -> String {
        let key = self.wallet.faucet_token_key();
        withdrawal_tokens::post_code(&withdrawal_tokens::post_secret(&key, gate))
    }

    /// Where this wallet's owner signs in with `provider` for the pass
    /// `gate`'s tokens need ([`Gate::sign_in_url`]); `None` where it needs
    /// none.
    pub fn withdrawal_sign_in_url(&self, gate: &Gate, provider: SignInProvider) -> Option<String> {
        gate.sign_in_url(provider, &self.withdrawal_post_code(gate))
    }

    /// Claim `gate`'s tokens with a post's address, a sign-in pass or both
    /// ([`TokenClaim`]), each token good for one [`Self::withdraw_with`]. The bridge is shown the post's secret, which
    /// only this wallet's seed gives, and blinded token requests; every
    /// response is checked against the gate's published key. Asking again
    /// with the same post, or a new pass of the same account, returns the
    /// same tokens, spent ones included: the caller keeps count of those it
    /// has used.
    pub async fn withdrawal_tokens<'a>(
        &self,
        gate: &Gate,
        claim: impl Into<TokenClaim<'a>>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.tokens_at(&self.withdraw_client()?, gate, claim.into())
            .await
    }

    /// The post gate of the bridge withdrawal `payment` was made for
    /// ([`Withdrawal::bridge`]), if it has one: the gate a replacement token
    /// for that withdrawal's claim ([`Self::claim_withdrawal_with`]) must
    /// come from, whatever bridge `withdraw` names now. Its status is read
    /// as a withdrawal already made reads it
    /// ([`bridge::parse_withdrawal_status`]): without the Lightning payout
    /// service or the policy, which recovering a spent coin does not need,
    /// and refused ([`bridge::ClientError::KeyChanged`]) unless it names the
    /// key kept with the withdrawal ([`Withdrawal::bridge_key`]), the one
    /// its acknowledgement is checked under.
    pub async fn withdrawal_bridge_gate(&self, payment: u64) -> Result<Option<Gate>, Error> {
        let withdrawal = self
            .wallet
            .withdrawal(payment)
            .ok_or(WalletError::NotAWithdrawal)?;
        Ok(self
            .bridge_of(withdrawal)
            .withdrawal_gate(&withdrawal.bridge_key)
            .await?)
    }

    /// [`Self::withdrawal_tokens`] claimed at the bridge withdrawal `payment`
    /// was made for, under that bridge's `gate`
    /// ([`Self::withdrawal_bridge_gate`]): the tokens a claim it refused
    /// for its token can be retried with there.
    pub async fn withdrawal_tokens_for<'a>(
        &self,
        payment: u64,
        gate: &Gate,
        claim: impl Into<TokenClaim<'a>>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let withdrawal = self
            .wallet
            .withdrawal(payment)
            .ok_or(WalletError::NotAWithdrawal)?;
        self.tokens_at(&self.bridge_of(withdrawal), gate, claim.into())
            .await
    }

    async fn tokens_at(
        &self,
        bridge: &BridgeClient,
        gate: &Gate,
        claim: TokenClaim<'_>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let key = self.wallet.faucet_token_key();
        let requests = withdrawal_tokens::requests(&key, gate).map_err(Error::Tokens)?;
        let responses = bridge
            .tokens(
                claim,
                &withdrawal_tokens::post_secret(&key, gate),
                &requests,
            )
            .await?;
        withdrawal_tokens::tokens(&key, gate, &responses).map_err(Error::Tokens)
    }

    /// [`Self::withdraw`] with the withdrawal token a gated bridge needs
    /// ([`Self::withdrawal_tokens`]). A gated bridge and no token is refused
    /// before any coin is made. The token is kept with the withdrawal until
    /// the bridge acknowledges the claim, so a claim retried after a failure
    /// carries the same one.
    pub async fn withdraw_with<S, F>(
        &mut self,
        script: Vec<u8>,
        amount: Value,
        token: Option<Vec<u8>>,
        timeout: Duration,
        sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.withdraw_onchain(script, amount, token, false, timeout, sleep)
            .await
    }

    /// [`Self::withdraw_with`] to a script this wallet may already have
    /// withdrawn to: the explicit override of the spec's rule that a
    /// withdrawal script is not reused, for a user with one L1 address. The
    /// payouts to that script are public on L1 and linked there by it.
    pub async fn withdraw_reusing_script<S, F>(
        &mut self,
        script: Vec<u8>,
        amount: Value,
        token: Option<Vec<u8>>,
        timeout: Duration,
        sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.withdraw_onchain(script, amount, token, true, timeout, sleep)
            .await
    }

    async fn withdraw_onchain<S, F>(
        &mut self,
        script: Vec<u8>,
        amount: Value,
        token: Option<Vec<u8>>,
        reuse_script: bool,
        timeout: Duration,
        sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let opening = WithdrawalOpening::Onchain {
            script,
            salt: rand::RngExt::random(&mut rng),
        };
        self.withdraw_opening(opening, amount, token, reuse_script, timeout, sleep)
            .await
    }

    /// What the network's Lightning payout service pays.
    pub async fn lightning_terms(&self) -> Result<PayoutTerms, Error> {
        Ok(self.payout_client().await?.status().await?)
    }

    /// What a Lightning address's service takes, asked through the payout
    /// service, which a browser can reach where the address's own service
    /// may send no usable CORS headers.
    pub async fn lightning_address(&self, address: &str) -> Result<AddressTerms, Error> {
        Ok(self.payout_client().await?.address(address).await?)
    }

    /// The routing fee cap the payout service quotes for paying `sats` to
    /// `to`, checked against its terms' limit
    /// ([`lightning::PayoutClient::fee_quote`]): what
    /// [`Self::pay_lightning_with_cap`] then funds on top of a fixed
    /// invoice's amount, or takes out of an open amount's budget.
    pub async fn lightning_fee_quote(&self, to: &str, sats: u64) -> Result<u64, Error> {
        let client = self.payout_client().await?;
        let terms = client.status().await?;
        Ok(client.fee_quote(to, sats, terms.fee_limit_sats).await?)
    }

    /// Pay `amount` sats over Lightning to `to`, a Lightning address or a
    /// BOLT11 invoice (amountless, or naming exactly `amount`), through the
    /// payout service: this wallet pays the service's standing request
    /// ([`lightning::PayoutTerms::request`]) as it pays anyone, through the
    /// service's courier, with the payout's [`lightning::Instructions`]
    /// sealed with the coin as its note, and the service pays Lightning once
    /// it holds the coin preconfirmed, or returns the coin to a fresh
    /// request of this wallet's when Lightning fails. The wallet need not
    /// stay online after the payment; [`Self::refresh_lightning`] follows it.
    /// Paying waits as [`Self::pay`] does, and an earlier sigil is landed
    /// first as it is there.
    ///
    /// `metadata` is a Lightning address's payment details as the user saw
    /// and approved them ([`Self::lightning_address`]): the service pays
    /// only invoices made under them. `None` takes what the address gives
    /// now.
    ///
    /// `intent` is the caller's name for this payment, which a retry gives
    /// again: one already made under it is returned, not made again, even
    /// after a restart; one recorded but not made is made under the same
    /// withdrawal. The withdrawal is recorded, and saved, before the payment
    /// is made, and the Glass payment is made under an intent naming the
    /// withdrawal, so it is found again from the history: a payment made
    /// whose record could not be saved fails as [`Error::PaymentAfterSpend`],
    /// naming it, and must not be made again.
    ///
    /// The coin funds no routing fee: the service sends a coin with no cap
    /// under no routing fee allowance, so it is paid only over a route that
    /// charges none. [`Self::pay_lightning_with_cap`] funds an approved cap
    /// ([`Self::lightning_fee_quote`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn pay_lightning<S, F>(
        &mut self,
        to: &str,
        amount: Value,
        metadata: Option<&str>,
        intent: Option<&str>,
        timeout: Duration,
        sleep: S,
    ) -> Result<LightningPayment, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.pay_lightning_with_cap(to, amount, 0, metadata, intent, timeout, sleep)
            .await
    }

    /// [`Self::pay_lightning`] with a routing fee cap of `fee_cap_sats`: the
    /// coin funds `amount`, what the payee receives, plus the cap, which
    /// the service sends the payment under (at most its own limit) and
    /// whose unused whole sats it returns once the payment settles. A retry
    /// under an intent must give the cap recorded for it
    /// ([`LightningPayment::fee_cap_sats`]), or fails as
    /// [`Error::IntentConflict`].
    #[allow(clippy::too_many_arguments)]
    pub async fn pay_lightning_with_cap<S, F>(
        &mut self,
        to: &str,
        amount: Value,
        fee_cap_sats: u64,
        metadata: Option<&str>,
        intent: Option<&str>,
        timeout: Duration,
        sleep: S,
    ) -> Result<LightningPayment, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.pay_lightning_with_token(
            to,
            amount,
            fee_cap_sats,
            None,
            metadata,
            intent,
            timeout,
            sleep,
        )
        .await
    }

    /// [`Self::pay_lightning_with_cap`] with the withdrawal token a service
    /// that requires one ([`lightning::PayoutTerms::token_required`]) spends
    /// at the bridge: the same tokens an on-chain withdrawal takes
    /// ([`Self::withdraw_with`]). Without one such a payment is refused
    /// ([`Error::TokenRequired`]) before anything is made, and so is one the
    /// bridge says it would not take, or that another withdrawal of this
    /// wallet has ([`Error::TokenRefused`]). A service that requires none is
    /// sent none, and `token` stays unused.
    ///
    /// The token of a Lightning payment whose coin came back unpaid
    /// ([`LightningState::Refunded`]) is taken again, for any destination,
    /// amount and cap: the bridge has it spent for that payment's withdrawal
    /// id, so the new payment goes under the same id
    /// ([`Wallet::lightning_withdrawal`]), which the service pays at most
    /// once. The token of one paid, or not known to have come back, is not.
    ///
    /// The token is saved with the payment's record. A retry under the
    /// intent sends that one, with the same withdrawal id, whatever `token`
    /// it gives; only if the bridge no longer takes it does `token` replace
    /// it, which it can while no coin is made.
    #[allow(clippy::too_many_arguments)]
    pub async fn pay_lightning_with_token<S, F>(
        &mut self,
        to: &str,
        amount: Value,
        fee_cap_sats: u64,
        token: Option<Vec<u8>>,
        metadata: Option<&str>,
        intent: Option<&str>,
        timeout: Duration,
        mut sleep: S,
    ) -> Result<LightningPayment, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let debit = Value(
            amount
                .0
                .checked_add(fee_cap_sats)
                .ok_or_else(|| Error::Lightning("Lightning debit overflows".into()))?,
        );
        if intent.is_some_and(|id| id.is_empty() || id.len() > crate::wallet::INTENT_ID_BYTES) {
            return Err(Error::InvalidIntent);
        }
        // An earlier payment that never returned is settled as `pay` would
        // settle it, before anything else: one that signed refuses this
        // payment, once, so a retry of a Lightning payment whose answer was
        // lost is not paid a second time.
        self.settle().await?;
        if !self.unmake_interrupted()
            && let Some(ids) = self.wallet.interrupted_payment().map(<[u64]>::to_vec)
        {
            self.refuse_interrupted().await;
            return Err(Error::PaymentInterrupted { ids });
        }
        let to = lightning::destination(to);
        self.reconcile_lightning();
        let earlier = intent.and_then(|intent| {
            self.wallet
                .lightning_payments()
                .iter()
                .find(|p| p.intent.as_deref() == Some(intent))
                .cloned()
        });
        if let Some(record) = &earlier {
            if record.fee_cap_sats != fee_cap_sats || !record.asks(to, amount, metadata) {
                return Err(Error::IntentConflict {
                    intent: record.intent.clone().expect("matched intent"),
                });
            }
            // Made: the answer is that payment, whatever the service says
            // of it. One reported lost or kept is no exception: its coin is
            // spent in this wallet's history and is paid on or returned
            // should it land or be settled, so paying again could pay twice.
            if record.state != LightningState::Recorded {
                return Ok(record.clone());
            }
        }
        // A recorded intent belongs to its original endpoint. The signed
        // standing request identifies the coin's recipient, but publishing
        // that request at another URL does not make it the status service.
        // A new one goes to the service the bridge names now, which is kept
        // with it before anything is paid.
        let service = match &earlier {
            Some(record) => record.service.clone(),
            None => self.bridge_status().await?.lightning,
        };
        let client = PayoutClient::with_transport(&service, self.transport.clone());

        // A wallet signs one sigil at a time: the last payment lands first,
        // so nothing is recorded for a payment that cannot be made. The
        // payments it lands are handed over as `pay` hands them.
        let mut waited = Duration::ZERO;
        if self.wallet.ratchet_pending() {
            let landed = self.land_earlier(timeout, &mut waited, &mut sleep).await?;
            // A delivery that fails is recorded on its transfer, and
            // `deliver_completed` tries it again.
            self.deliver_landed(&landed).await;
        }
        let terms = client.status().await?;
        // A paused service pays nothing out until its operator settles it:
        // a coin paid to it now would wait as long.
        if let Some(paused) = &terms.paused {
            return Err(Error::Lightning(format!(
                "the Lightning payout service is paused: {paused}"
            )));
        }
        // A coin it receives outside its withdrawal window only comes back.
        let window = terms.window().map_err(|e| {
            Error::Lightning(format!(
                "the Lightning payout service names no readable withdrawal window: {e}"
            ))
        })?;
        if let Some(now) = self.now() {
            window.check(now).map_err(Error::WithdrawalsShut)?;
        }
        let network = terms.network().ok_or_else(|| {
            Error::Lightning("the Lightning payout service pays on an unknown network".into())
        })?;
        let request = self
            .network
            .parse_lightning_request(&terms.request, &terms.courier)?;
        if fee_cap_sats > terms.fee_limit_sats {
            return Err(Error::Lightning(
                "Routing fee policy changed. Review the payment again.".into(),
            ));
        }
        if amount.0 < terms.min_sats || amount.0 > terms.max_sats {
            return Err(Error::Lightning(format!(
                "Lightning payments are {} to {} sats",
                terms.min_sats, terms.max_sats
            )));
        }
        let token = match terms.token_required {
            true => Some(
                self.checked_lightning_token(earlier.as_ref(), token)
                    .await?,
            ),
            false => None,
        };
        let too_long = |instructions: &lightning::Instructions| {
            instructions.encode().len() > crate::message::MAX_NOTE_BYTES
        };
        const TOO_LONG: &str = "the payout instructions are too long to send with the coin";
        let record = match earlier {
            Some(record) => {
                // A restart signs the same standing request with a fresh
                // nonce: its terms are what must not have changed.
                let original = self.parse_request(&record.request)?;
                if record.network != terms.network || !same_terms(&original, &request) {
                    return Err(Error::Lightning("the Lightning payout service changed the network or receiving request for this payment".into()));
                }
                if let LightningDestination::Invoice { invoice } = &record.to {
                    let now = self.now().ok_or(Error::MissingConfig(
                        "a clock is required to check Lightning invoice expiry",
                    ))?;
                    parse_lightning_invoice(invoice, Some(network), now)
                        .map_err(|e| Error::Lightning(e.to_string()))?;
                }
                // Saved before the payment is made, as with a new record.
                if let Some(token) = token
                    && self.wallet.lightning_token(&record.payout) != Some(token.as_slice())
                {
                    let before = self.wallet.clone();
                    self.wallet.set_lightning_token(&record.payout, token);
                    if too_long(&self.wallet.lightning_instructions(&record)) {
                        self.wallet = before;
                        return Err(Error::Lightning(TOO_LONG.into()));
                    }
                    self.persist_or_restore(before).await?;
                }
                record
            }
            None => {
                if !is_lightning_address(to) && to.len() > lightning::MAX_INVOICE_CHARS {
                    return Err(Error::Lightning(format!(
                        "a Lightning invoice paid through the payout service is at most {} characters",
                        lightning::MAX_INVOICE_CHARS
                    )));
                }
                let destination = if is_lightning_address(to) {
                    let address = to.to_ascii_lowercase();
                    let metadata = match metadata {
                        Some(metadata) => metadata.to_owned(),
                        // What the address takes now, through the service.
                        None => {
                            let terms = client.address(&address).await?;
                            let msat = amount.0.saturating_mul(1_000);
                            if msat < terms.min_msat || msat > terms.max_msat {
                                return Err(Error::Lightning(format!(
                                    "{address} takes {} to {} sats",
                                    terms.min_msat.div_ceil(1_000),
                                    terms.max_msat / 1_000
                                )));
                            }
                            terms.metadata
                        }
                    };
                    LightningDestination::Address {
                        address,
                        metadata_hash: glass_core::lightning::lnurl_metadata_hash(&metadata),
                    }
                } else {
                    let now = self.now().ok_or(Error::MissingConfig(
                        "a clock is required to check Lightning invoice expiry",
                    ))?;
                    let parsed = parse_lightning_invoice(to, Some(network), now)
                        .map_err(|e| Error::Lightning(e.to_string()))?;
                    parsed
                        .check_amount(amount)
                        .map_err(|e| Error::Lightning(e.to_string()))?;
                    LightningDestination::Invoice {
                        invoice: parsed.invoice,
                    }
                };
                if debit > self.wallet.balance() {
                    return Err(Error::Balance(BalanceError::InsufficientBalance));
                }
                // The refund address is issued on the running wallet only,
                // and saved with the payment's record in one save once the
                // instructions are known to fit: a payment refused here
                // leaves no address behind, whose mailbox every later pull
                // would ask the courier about for nothing.
                let before = self.wallet.clone();
                self.wallet.new_address();
                let refund = self
                    .request_at(
                        self.wallet.addresses_issued() - 1,
                        None,
                        Some("Lightning refund".into()),
                    )
                    .and_then(|request| Ok(request.encode()?));
                let refund = match refund {
                    Ok(refund) => refund,
                    Err(e) => {
                        self.wallet = before;
                        return Err(e);
                    }
                };
                let record = LightningPayment {
                    payout: hex::encode(rand::random::<[u8; 16]>()),
                    to: destination,
                    fee_cap_sats,
                    amount,
                    network: terms.network.clone(),
                    service,
                    request: terms.request.clone(),
                    refund,
                    salt: lightning::Instructions::new_salt(),
                    intent: intent.map(str::to_owned),
                    payment: None,
                    state: LightningState::Recorded,
                    reason: None,
                };
                // Saved before the payment is made: a retry under the same
                // intent, after a restart even, makes it under this
                // withdrawal, which the service pays once. A save that
                // fails leaves the wallet as it was, without the address.
                self.wallet.add_lightning_payment(record.clone());
                if let Some(token) = token {
                    self.wallet.set_lightning_token(&record.payout, token);
                }
                // Refused before anything is saved: instructions that do
                // not fit in a note could not be sent with the coin.
                if too_long(&self.wallet.lightning_instructions(&record)) {
                    self.wallet = before;
                    return Err(Error::Lightning(TOO_LONG.into()));
                }
                self.persist_or_restore(before).await?;
                record
            }
        };
        let id = record.payout.clone();
        let instructions = self.wallet.lightning_instructions(&record);
        let glass_intent = lightning_intent(&id);
        // The record is brought up to date in `pay`'s last save, and saved
        // with it: storage never holds the payment made but its record still
        // unpaid, which a retry could not tell from one never made.
        let recorded = |wallet: &mut Wallet<P>| settle_record(wallet, &id);
        let paid = self
            .pay_recording(
                vec![Recipient {
                    to: request,
                    amount: Some(debit),
                    destination: None,
                    tell_sender: false,
                    intent: Some(glass_intent.clone()),
                    // The service is no payee who could add this wallet
                    // as a contact.
                    attach_card: Some(false),
                    expect: None,
                    require_unpaid: false,
                    listed: None,
                    note: Some(instructions.encode()),
                }],
                timeout.saturating_sub(waited),
                sleep,
                true,
                None,
                recorded,
            )
            .await;
        // Once `pay` has saved the record up to date with its payment, this
        // returns with nothing more awaited: a caller that stopped waiting
        // now would hold neither the answer nor any marker of the payment.
        let committed = |service: &Self| {
            service
                .wallet
                .lightning_payments()
                .iter()
                .find(|p| p.payout == id && p.state != LightningState::Recorded)
                .cloned()
        };
        if let Some(committed) = committed(self) {
            // Made by an earlier call under the same withdrawal: the answer
            // is that payment.
            return match paid {
                Ok(_) | Err(Error::IntentPaid { .. }) => Ok(committed),
                Err(e) => Err(e),
            };
        }
        // `pay` made nothing to save, or its save did not hold: the record is
        // settled here, from what the wallet holds now.
        let payment = self.lightning_sent(&glass_intent);
        // Made, but storage could not be shown to hold it: `pay`'s own
        // error says so, and the record follows on the next call.
        let paid = match (paid, payment) {
            (Err(Error::IntentPaid { .. }), Some(_)) => Ok(()),
            (Err(e), Some(_)) => return Err(e),
            (paid, _) => paid.map(|_| ()),
        };
        if paid.is_err() && payment.is_none() && self.wallet.interrupted_payment().is_none() {
            self.wallet.drop_unpaid_lightning(&id);
        } else {
            self.settle_record(&id);
        }
        let saved = self.persist().await;
        paid?;
        if let Err(cause) = saved {
            // The payment is made and in storage under its intent; only its
            // record's state is not. A caller told only of the failure might
            // pay twice.
            return Err(match payment {
                Some(id) => Error::PaymentAfterSpend {
                    ids: vec![id],
                    cause: Box::new(cause),
                },
                None => cause,
            });
        }
        self.wallet
            .lightning_payments()
            .iter()
            .find(|p| p.payout == id)
            .cloned()
            .ok_or_else(|| Error::Lightning("the payment was not made".into()))
    }

    /// The token a Lightning payment is to be made with, which the bridge
    /// says it would take now: the one `earlier`, its record, has, or else
    /// `offered`. A coin sent with a token the bridge refuses only comes
    /// back, so it is asked first, as for an on-chain withdrawal; its yes
    /// reserves nothing.
    async fn checked_lightning_token(
        &self,
        earlier: Option<&LightningPayment>,
        offered: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let payout = earlier.map(|p| p.payout.as_str());
        let kept = payout
            .and_then(|payout| self.wallet.lightning_token(payout))
            .map(<[u8]>::to_vec);
        let offered = offered.filter(|token| Some(token) != kept.as_ref());
        let bridge = self.withdraw_client()?;
        let mut refused = Error::TokenRequired;
        for token in kept.into_iter().chain(offered) {
            if self.wallet.withdrawal_token_taken(&token, payout) {
                refused = Error::TokenRefused(TOKEN_IN_USE.into());
                continue;
            }
            // Another payment that has it, not refused above, came back:
            // the bridge may well have the token spent, for the withdrawal
            // id this payment then takes over.
            let returned = self
                .wallet
                .lightning_with_token(&token)
                .any(|p| Some(p.payout.as_str()) != payout);
            let checked = match returned {
                true => bridge.check_returned_token(&token).await,
                false => bridge.check_token(&token).await,
            };
            match checked {
                Ok(()) => return Ok(token),
                Err(bridge::ClientError::Token(reason)) => refused = Error::TokenRefused(reason),
                Err(e) => return Err(e.into()),
            }
        }
        Err(refused)
    }

    /// Refuse `token` for an on-chain withdrawal if a Lightning payment has
    /// it: one that came back too, as the bridge has its token spent.
    fn refuse_lightning_token(&self, token: &[u8]) -> Result<(), Error> {
        if self.wallet.returned_lightning_token(token) {
            return Err(Error::TokenRefused(TOKEN_LIGHTNING_ONLY.into()));
        }
        match self.wallet.lightning_with_token(token).next() {
            Some(_) => Err(Error::TokenRefused(TOKEN_IN_USE.into())),
            None => Ok(()),
        }
    }

    /// Discard the saved authorization for an unpaid attempt after the caller
    /// explicitly chooses to start a separate payment.
    pub async fn cancel_unpaid_lightning(&mut self, intent: &str) -> Result<(), Error> {
        self.settle().await?;
        if self.wallet.interrupted_payment().is_some() {
            return Err(Error::Lightning(
                "check the interrupted payment before starting another".into(),
            ));
        }
        let Some(record) = self
            .wallet
            .lightning_payments()
            .iter()
            .find(|p| p.intent.as_deref() == Some(intent))
        else {
            return Ok(());
        };
        if record.state != LightningState::Recorded
            || self
                .lightning_sent(&lightning_intent(&record.payout))
                .is_some()
        {
            return Err(Error::Lightning(
                "the earlier payment was made; check Activity".into(),
            ));
        }
        let payout = record.payout.clone();
        let before = self.wallet.clone();
        self.wallet.drop_unpaid_lightning(&payout);
        self.persist_or_restore(before).await
    }

    /// Settle the Lightning payments left recorded by a call that never
    /// returned: one whose payment is in the history under its intent is
    /// being paid on. An unpaid record with a caller intent can be resumed. A
    /// payment not yet known to have been made or unmade (an interrupted
    /// `pay`) is left for the next payment or open to settle.
    fn reconcile_lightning(&mut self) {
        if self.wallet.interrupted_payment().is_some() {
            return;
        }
        let recorded: Vec<String> = self
            .wallet
            .lightning_payments()
            .iter()
            .filter(|p| p.state == LightningState::Recorded)
            .map(|p| p.payout.clone())
            .collect();
        for payout in recorded {
            self.settle_record(&payout);
        }
    }

    /// Bring the record of withdrawal `payout`, still recorded, up to date with the
    /// history, keeping unpaid named records available for retry.
    fn settle_record(&mut self, payout: &str) {
        settle_record(&mut self.wallet, payout);
    }

    /// The history id of the sent payment made under `intent`, if any.
    fn lightning_sent(&self, intent: &str) -> Option<u64> {
        sent_under(&self.wallet, intent)
    }

    /// Ask each Lightning payment not yet paid or paid back where it stands,
    /// at the payout service it was made through, and keep what it says
    /// ([`Self::lightning_status_requests`], [`fetch_lightning_statuses`],
    /// [`Self::apply_lightning_statuses`]). The service configured now is
    /// not asked about payments made through another, nor needed for them.
    /// Returns every Lightning payment.
    pub async fn refresh_lightning(&mut self) -> Result<Vec<LightningPayment>, Error> {
        let requests = self.lightning_status_requests();
        let statuses = fetch_lightning_statuses(requests).await;
        self.apply_lightning_statuses(statuses).await
    }

    /// The payouts to ask about, every Lightning payment not yet paid or
    /// paid back, grouped by the payout service each was made through
    /// ([`LightningPayment::service`]), with a client of that service:
    /// a withdrawal's id goes to its own service only, which alone knows
    /// it. Reads the wallet only, so a caller can ask without holding the
    /// wallet while it waits.
    pub fn lightning_status_requests(&self) -> Vec<LightningStatusRequest> {
        let mut requests: Vec<LightningStatusRequest> = Vec::new();
        for p in self.wallet.lightning_payments().iter().filter(|p| {
            !p.state.is_final()
                && (p.payment.is_some()
                    || self.lightning_sent(&lightning_intent(&p.payout)).is_some())
        }) {
            // Payments with a token may share a withdrawal id with others
            // that came back: each is asked about by its refund address.
            let refund = self
                .wallet
                .lightning_token(&p.payout)
                .and_then(|_| self.parse_request(&p.refund).ok())
                .map(|refund| hex::encode(refund.opening.address().0));
            let lookup = LightningLookup {
                payout: p.payout.clone(),
                withdrawal: self.wallet.lightning_withdrawal(&p.payout).to_owned(),
                refund,
                was_refunding: p.state == LightningState::Refunding,
            };
            match requests.iter_mut().find(|r| r.service == p.service) {
                Some(request) => request.lookups.push(lookup),
                None => requests.push(LightningStatusRequest {
                    service: p.service.clone(),
                    client: PayoutClient::with_transport(&p.service, self.transport.clone()),
                    lookups: vec![lookup],
                }),
            }
        }
        requests
    }

    /// Keep what the payout services said of each payout
    /// ([`fetch_lightning_statuses`]). An answer is taken only from the
    /// service the payment was made through ([`LightningPayment::service`]);
    /// one from any other is passed over. A payment is called paid only on
    /// evidence that verifies against what it paid for: the status names the
    /// withdrawal and amount, and the invoice paid is of the payment's Lightning
    /// network, names the amount (or is the very invoice pasted, which may
    /// name none), commits to the address's metadata when it commits to a
    /// description, and has a preimage whose SHA-256 is its payment hash.
    /// Returns every Lightning payment; fails only if no status was
    /// answered and accepted (changed or not) and nothing changed: one good
    /// answer, even one that changes nothing, makes the refresh succeed
    /// beside lookups that failed.
    pub async fn apply_lightning_statuses(
        &mut self,
        statuses: Vec<LightningStatusAnswer>,
    ) -> Result<Vec<LightningPayment>, Error> {
        self.settle_lightning().await?;
        self.reconcile_lightning();
        // The answers are kept on a copy, installed only once storage holds
        // it ([`Self::persist_installing`]): a save that fails, or that its
        // caller stops waiting for, leaves the running wallet, and all it
        // shows, as storage is known to hold it.
        let mut next = self.wallet.clone();
        let mut changed = false;
        // Whether any lookup was answered with a status accepted for its
        // payment, whether or not it moved it.
        let mut answered = false;
        let mut first_error = None;
        for LightningStatusAnswer {
            service,
            id,
            was_refunding,
            status,
        } in statuses
        {
            let Some(payment) = self
                .wallet
                .lightning_payments()
                .iter()
                .find(|p| p.payout == id && p.service == service && !p.state.is_final())
                .cloned()
            else {
                continue;
            };
            let made = payment
                .payment
                .or_else(|| self.lightning_sent(&lightning_intent(&payment.payout)));
            if made.is_none() {
                continue;
            }
            let status = match status {
                Ok(status) => status,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            };
            let state = match status {
                None => None,
                Some(status)
                    if status.id != self.wallet.lightning_withdrawal(&payment.payout)
                        || status.amount != payment.amount.0 =>
                {
                    first_error.get_or_insert(lightning::ClientError::Malformed);
                    None
                }
                Some(status) => match status.state.as_str() {
                    "paid" => match verify_paid(&payment, &status) {
                        Some(state) => Some(state),
                        None => {
                            first_error.get_or_insert(lightning::ClientError::Malformed);
                            None
                        }
                    },
                    "refunding" => Some((LightningState::Refunding, status.reason)),
                    "refunded" => Some((LightningState::Refunded, status.reason)),
                    "sending" => Some((LightningState::Sending, status.reason)),
                    "lost" => Some((LightningState::Lost, status.reason)),
                    "kept" => Some((LightningState::Kept, status.reason)),
                    _ => None,
                },
            };
            answered |= state.is_some();
            let record = next
                .lightning_payment_mut(&payment.payout)
                .expect("listed above");
            if record.payment != made {
                record.payment = made;
                changed = true;
            }
            // An answer older than one already kept (two scans crossing)
            // never moves a payment back: sending, lost or kept, then
            // refunding, then paid or refunded; but a coin reported lost is
            // not coming back ([`LightningState::yields_to`]).
            if let Some((state, reason)) = state
                && (record.state != LightningState::Refunding
                    || state != LightningState::Lost
                    || was_refunding)
                && record.state.yields_to(&state)
                && (record.state != state || record.reason != reason)
            {
                record.state = state;
                record.reason = reason;
                changed = true;
            }
        }
        // Nothing changed, but storage may not hold what the running wallet
        // does (a save whose outcome could not be read back): it is saved
        // again before a state is reported as kept.
        if changed {
            self.persist_installing(next).await?;
        } else {
            self.ensure_saved().await?;
        }
        match first_error {
            Some(e) if !changed && !answered => Err(e.into()),
            _ => Ok(self.wallet.lightning_payments().to_vec()),
        }
    }

    /// Settle a save of Lightning payments' states whose outcome is not
    /// known ([`Self::lightning_in_doubt`]) by what storage holds, as a
    /// payment in doubt is settled ([`Self::settle`], which calls this, so
    /// before any call that can save the wallet): if storage holds that
    /// save's keyfile, the running wallet takes its Lightning payments
    /// whole, its backup falls due as after the save that wrote them, and
    /// nothing is then saved over them from an older state.
    /// Storage that cannot be read, or holds no keyfile that decodes,
    /// leaves the question open, and the call fails.
    async fn settle_lightning(&mut self) -> Result<(), Error> {
        let Some(revision) = self.lightning_in_doubt else {
            return Ok(());
        };
        // A keyfile that does not decode says nothing of what the save
        // wrote: the question stays open, as a payment's does.
        let stored = self
            .storage
            .load()
            .await?
            .map(|stored| self.read_keyfile(&stored))
            .transpose()?;
        if let Some(stored) = stored
            && stored.revision() == revision
        {
            let mut adopted = false;
            for payment in stored.lightning_payments() {
                if let Some(record) = self.wallet.lightning_payment_mut(&payment.payout)
                    && record != payment
                {
                    record.clone_from(payment);
                    adopted = true;
                }
            }
            // What storage holds has changed since the last backup, as
            // after the save that wrote it.
            if adopted {
                self.backup_due = true;
                self.backup_too_large = false;
            }
        }
        self.lightning_in_doubt = None;
        Ok(())
    }

    /// The Lightning payments made through the Lightning payout service, oldest first,
    /// as last refreshed.
    pub fn lightning_payments(&self) -> &[LightningPayment] {
        self.wallet.lightning_payments()
    }

    /// A withdrawal is recorded as under way with the save that holds its
    /// coin, as a payment is ([`Self::pay_inner`];
    /// [`crate::wallet::PaymentAttempt`]), and the record dropped once the
    /// attempt has returned. One that never returned and signed nothing is
    /// unmade, here and at [`Self::open`], with its opening and token, so
    /// withdrawing again withdraws once; one that signed stands, and this
    /// withdrawal is refused once, naming it
    /// ([`Error::PaymentInterrupted`]). The same goes for an earlier `pay`.
    async fn withdraw_opening<S, F>(
        &mut self,
        opening: WithdrawalOpening,
        amount: Value,
        token: Option<Vec<u8>>,
        reuse_script: bool,
        timeout: Duration,
        sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.settle().await?;
        // Before the reuse check: an unsigned coin to this script is
        // unmade, not counted as a withdrawal to it.
        if !self.unmake_interrupted()
            && let Some(ids) = self.wallet.interrupted_payment().map(<[u64]>::to_vec)
        {
            self.refuse_interrupted().await;
            return Err(Error::PaymentInterrupted { ids });
        }
        // A caller that stops waiting (drops this future) after the coin is
        // saved leaves the record: it is acted on before another call can
        // change or save the wallet, as for `pay`.
        let active = ActivePayment::start(self);
        let withdrawn = active
            .0
            .withdraw_attempt(opening, amount, token, reuse_script, timeout, sleep)
            .await;
        let service = &mut *active.0;
        // The record is dropped with one more save, and what the caller is
        // told goes by what storage then holds. If storage holds the
        // record, or cannot say, it is kept here too, so this process goes
        // by what a reopened wallet might.
        let Err(readable) = service.drop_payment_record().await else {
            return withdrawn;
        };
        match withdrawn {
            // The caller would be told its withdrawal is in the wallet,
            // unsigned, though the next open unmakes it. It is unmade now.
            // Known to be in storage, the failure is an ordinary one:
            // nothing was made, here or after a reload. With storage
            // unreadable a reload might still find the coin, so the outcome
            // is uncertain, and a caller keeps the withdrawal's token
            // reserved until the stored wallet can be read.
            Err(Error::WithdrawalAfterSpend { cause, .. }) if service.unmake_interrupted() => {
                // Storage may still hold the withdrawal: saved unmade before
                // anything is backed up or spent ([`Self::settle`]).
                service.unmade_unsaved = true;
                if readable {
                    Err(*cause)
                } else {
                    Err(Error::PaymentOutcomeUncertain)
                }
            }
            withdrawn => withdrawn,
        }
    }

    async fn withdraw_attempt<S, F>(
        &mut self,
        opening: WithdrawalOpening,
        amount: Value,
        token: Option<Vec<u8>>,
        reuse_script: bool,
        timeout: Duration,
        mut sleep: S,
    ) -> Result<Withdrawn, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let bridge = self.withdraw_client()?;
        // A script already withdrawn to is refused before anything else:
        // the answer is the wallet's own and needs no bridge. Every earlier
        // withdrawal counts, whatever became of it, since the bridge was
        // or may yet be handed its opening and may yet pay it.
        if !reuse_script && let Some(payment) = self.wallet.withdrawn_to(opening.onchain_script()) {
            return Err(Error::WithdrawalScriptReused { payment });
        }
        let mut waited = Duration::ZERO;
        if self.wallet.ratchet_pending()
            && self
                .ratchet_until(timeout, &mut waited, &mut sleep)
                .await?
                .is_none()
        {
            return Err(WalletError::PublicationPending.into());
        }
        // The key this withdrawal's acknowledgements are checked against is
        // the one this answer gives, kept with the withdrawal from before
        // its coin is made. An answer naming no Lightning payout service is
        // refused too: withdrawing offers both or neither.
        let status = bridge.status().await?;
        status
            .policy
            .check(opening.onchain_script(), amount)
            .map_err(Error::Policy)?;
        // A coin made outside the bridge's window is spent and its claim
        // refused. Judged by this wallet's clock: the bridge's decides.
        if let Some(now) = self.now() {
            status.window.check(now).map_err(Error::WithdrawalsShut)?;
        }
        if status.gate.is_some() {
            // A coin made with a token the bridge will not take is spent
            // and cannot be claimed, so the bridge is asked first. Its yes
            // reserves nothing; a token another coin takes in between is
            // found out at the claim, which stays retryable.
            let token = token.as_deref().ok_or(Error::TokenRequired)?;
            // Kept for a Lightning payment, which may yet send it: the
            // bridge does not know that, so its yes would not tell.
            self.refuse_lightning_token(token)?;
            match bridge.check_token(token).await {
                Ok(()) => {}
                Err(bridge::ClientError::Token(reason)) => {
                    return Err(Error::TokenRefused(reason));
                }
                Err(e) => return Err(e.into()),
            }
        }
        if amount > self.wallet.balance() {
            return Err(Error::Balance(BalanceError::InsufficientBalance));
        }
        let script = opening.onchain_script().to_vec();
        // The wallet as it stands, to go back to if the coin cannot be
        // saved: nothing has left this process until it is.
        let unspent = self.wallet.clone();
        // The bridge asked is kept with the withdrawal, as its key is: the
        // claim goes to it, wherever `withdraw` points by then.
        let asked = self.network.withdraw.clone().expect("the client's own");
        self.wallet
            .withdraw(opening, amount, asked, status.bridge)?;
        let now = self.now();
        let id = self.wallet.last_transfer().expect("just recorded").id;
        self.wallet.stamp_transfer(id, now);
        let key = self.wallet.withdrawal_key(id).expect("a withdrawal");
        if let Some(token) = token {
            self.wallet.set_withdrawal_token(id, token);
        }
        // Saved with the coin: a process stopped from here on leaves the
        // record of it for the next open.
        self.wallet.begin_payment(&unspent);
        // From here the withdrawal is in this wallet: every failure says
        // so, so a caller can tell an attempt that made a coin from one
        // that did not without counting transfers.
        let after_spend = |cause| Error::WithdrawalAfterSpend {
            id,
            key,
            cause: Box::new(cause),
        };
        // A failed save does not say what is in storage: a keyfile can be
        // replaced and the failure come after, from making it durable. So
        // storage is read back before the coin is called unmade
        // ([`Self::persist_or_restore`]).
        //
        // - It holds another keyfile: the coin was never saved. The wallet
        //   goes back to what it was, the token with it, and the failure is
        //   an ordinary one, so nothing counts the token as used for a coin
        //   a reload does not have.
        // - It holds this withdrawal, or nothing is known of what it holds:
        //   a reload may find the coin, so it stays, and the failure names
        //   the payment. Publishing is left to a later turn.
        if let Err(e) = self.persist_or_restore(unspent).await {
            if self.wallet.withdrawal_key(id) == Some(key) {
                return Err(after_spend(e));
            }
            return Err(e);
        }
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        let published = loop {
            // Not `publish`, which would unmake this coin as interrupted.
            match self.publish_with(true).await {
                Err(Error::PublisherBacklogged | Error::NotOnLedger) if waited < timeout => {
                    let step = self.poll().min(timeout - waited);
                    sleep(step).await;
                    waited += step;
                }
                result => break result.map_err(after_spend)?,
            }
        };
        // With the receipt held the claim goes to the bridge pending the
        // sigil, like a payee's coin; the bridge completes it.
        // A bridge outage is a delivery failure, not a second opportunity to
        // spend. Even a bad acknowledgement must not skip ratcheting.
        let first_claim = if self.holds_receipt() {
            self.try_withdrawal_claim(id).await
        } else {
            Ok((None, None))
        };
        let ratcheted = if timeout.is_zero() {
            None
        } else {
            self.ratchet_until(timeout, &mut waited, &mut sleep)
                .await
                .map_err(after_spend)?
        };
        let (mut acknowledged, mut claim_error) = first_claim.map_err(after_spend)?;
        if acknowledged.is_none()
            && self
                .transfer(id)
                .is_some_and(|t| matches!(t.status, Status::Confirmed | Status::Delivered))
        {
            (acknowledged, claim_error) =
                self.try_withdrawal_claim(id).await.map_err(after_spend)?;
        }
        Ok(Withdrawn {
            id,
            key,
            script,
            published,
            acknowledged,
            claim_token_refused: claim_error
                .as_ref()
                .is_some_and(|(_, for_token)| *for_token),
            claim_error: claim_error.map(|(message, _)| message),
            ratcheted,
        })
    }

    /// Keep ordinary bridge failures reviewable in the withdrawal result.
    /// Authentication, local wallet and persistence failures remain hard errors.
    async fn try_withdrawal_claim(
        &mut self,
        payment: u64,
    ) -> Result<(Option<bridge::Acknowledged>, Option<(String, bool)>), Error> {
        match self.claim_withdrawal(payment).await {
            Ok(acknowledged) => Ok((Some(acknowledged), None)),
            Err(Error::Bridge(error)) => {
                let for_token = matches!(error, bridge::ClientError::Token(_));
                Ok((None, Some((error.to_string(), for_token))))
            }
            Err(error) => Err(error),
        }
    }

    /// Hand the bridge the claim for withdrawal `payment`: the coin's
    /// handoff — pending, with the receipt, or its proof once ratcheted on —
    /// and the opening. The acknowledgement is checked under the bridge key
    /// kept with the withdrawal ([`Withdrawal::bridge_key`]), not the one
    /// the bridge reports now, and kept; the bridge answers with the same one for a
    /// claim it already holds. A settled claim's outcome is recorded too.
    /// For an expired attempt, re-publish a pending finalisation (proving
    /// death before replacement); clear expiry only after the bridge's new
    /// acknowledgement verifies. Failed requests remain retryable.
    pub async fn claim_withdrawal(&mut self, payment: u64) -> Result<bridge::Acknowledged, Error> {
        self.settle().await?;
        let (bridge, key) = {
            let withdrawal = self
                .wallet
                .withdrawal(payment)
                .ok_or(WalletError::NotAWithdrawal)?;
            (self.bridge_of(withdrawal), withdrawal.bridge_key)
        };
        if self.wallet.withdrawal(payment).is_some_and(|w| {
            matches!(
                w.outcome,
                Some(WithdrawalOutcome::Expired | WithdrawalOutcome::Rejected(_))
            )
        }) && self.wallet.ratchet_pending()
        {
            // publish proves the old candidate dead before re-signing and
            // persists the replacement before submitting it. A failed
            // bridge request must retain both it and the expired outcome.
            self.publish().await?;
        }
        let claim = self
            .wallet
            .withdrawal_claim(payment, self.network.consensus.uniqueness_window)?;
        let expected = claim.key();
        let token = self
            .wallet
            .withdrawal(payment)
            .and_then(|w| w.token.clone());
        let acknowledged = bridge.submit_with(&claim, token.as_deref()).await?;
        if acknowledged.key != expected {
            return Err(Error::WrongClaim);
        }
        if !verify_acknowledgement(&key, &expected, &acknowledged.acknowledgement) {
            return Err(Error::BadAcknowledgement);
        }
        let outcome = self.withdrawal_outcome(payment, &acknowledged.state)?;
        self.wallet
            .mark_claimed(payment, acknowledged.acknowledgement);
        if let Some(outcome) = outcome {
            self.wallet.mark_settled(payment, outcome);
        }
        // Handed over, as a payee's coin is on delivery. Match the shared
        // delivery contract: retries never emit a second handoff notification.
        let transfer = self.transfer(payment).expect("existing payment");
        self.wallet.mark_delivered(payment);
        self.wallet.count_revision();
        let snapshot = self.wallet.to_keyfile();
        // Keep delivery retryable if saving fails or the caller cancels it.
        self.wallet.restore_delivery(&transfer);
        self.save_snapshot(&snapshot).await?;
        self.wallet.mark_delivered(payment);
        if !transfer.handoff_delivered {
            self.emit(Event::PaymentDelivered(
                self.transfer(payment).expect("existing payment"),
            ));
        }
        Ok(acknowledged)
    }

    /// [`Self::claim_withdrawal`] with another withdrawal token: for an
    /// unacknowledged withdrawal whose own token a gated bridge would not
    /// take. The token replaces the one kept with the withdrawal, and is
    /// saved before the claim is made. The bridge's key is not read here: a
    /// caller first reads the withdrawal's gate
    /// ([`Self::withdrawal_bridge_gate`]), which refuses a bridge no longer
    /// under the kept key, so a token is not handed to one that would spend
    /// it on a claim whose acknowledgement is then refused.
    pub async fn claim_withdrawal_with(
        &mut self,
        payment: u64,
        token: Vec<u8>,
    ) -> Result<bridge::Acknowledged, Error> {
        self.settle().await?;
        self.refuse_lightning_token(&token)?;
        if !self.wallet.set_withdrawal_token(payment, token) {
            return Err(WalletError::NotAWithdrawal.into());
        }
        self.persist().await?;
        self.claim_withdrawal(payment).await
    }

    /// Ask the bridge where every claimed, unsettled withdrawal stands, and
    /// record the outcomes it reports. Process all withdrawals and save valid
    /// outcomes before returning the first per-withdrawal error, if any.
    /// On success, return every withdrawal, oldest first, as it stands after.
    pub async fn refresh_withdrawals(&mut self) -> Result<Vec<Withdrawal>, Error> {
        let (_, polled) = self.poll_withdrawals().await?;
        polled.map(|()| self.wallet.withdrawals().to_vec())
    }

    /// [`Self::refresh_withdrawals`], telling apart what it learnt of each
    /// withdrawal. The outer error is the wallet's or its storage's
    /// (settling, saving the outcomes learnt); the inner one the first
    /// per-withdrawal failure, after every withdrawal was asked after.
    /// Alongside it, the claimed withdrawals whose bridge answered that it
    /// holds no claim of theirs: their acknowledgement is kept, but the
    /// bridge has lost the claim, so only handing it over again
    /// ([`Self::claim_withdrawal`]) gets it paid. A claimed, unsettled
    /// withdrawal not named there either was confirmed held, under its
    /// saved key, or failed to be asked after
    /// ([`Self::poll_withdrawals_held`] tells which).
    pub async fn poll_withdrawals(&mut self) -> Result<(Vec<u64>, Result<(), Error>), Error> {
        let (unheld, _, polled) = self.poll_withdrawals_held().await?;
        Ok((unheld, polled))
    }

    /// [`Self::poll_withdrawals`], naming also the claimed withdrawals whose
    /// bridge answered that it holds the claim, under its saved key, in a
    /// record that verified: `(unheld, held, first error)`. One in neither
    /// list failed to be asked after. Held means the bridge holds a record
    /// of the claim, not that it will pay it: a record whose outcome the poll
    /// finds expired or rejected is held too, and is to be claimed again
    /// ([`Self::withdrawals_to_claim`]).
    pub async fn poll_withdrawals_held(
        &mut self,
    ) -> Result<(Vec<u64>, Vec<u64>, Result<(), Error>), Error> {
        self.settle().await?;
        let open: Vec<u64> = self
            .wallet
            .withdrawals()
            .iter()
            .filter(|w| w.claimed() && w.outcome.is_none())
            .map(|w| w.payment)
            .collect();
        let mut changed = false;
        let mut first_error = None;
        let mut unheld = Vec::new();
        let mut held = Vec::new();
        for payment in open {
            // A failed request or invalid reply affects only this withdrawal.
            // `Ok(Err(()))`: the bridge holds no claim of it; `Ok(Ok(_))`:
            // a verified record, with the outcome it settles, if any.
            let result = async {
                let key = self.wallet.withdrawal_key(payment).expect("a withdrawal");
                let withdrawal = self.wallet.withdrawal(payment).expect("a withdrawal");
                let (bridge, bridge_key) = (self.bridge_of(withdrawal), withdrawal.bridge_key);
                let Some(record) = bridge.claim(&key).await? else {
                    return Ok(Err(()));
                };
                if record.key != key {
                    return Err(Error::WrongClaim);
                }
                if !verify_acknowledgement(&bridge_key, &key, &record.acknowledgement) {
                    return Err(Error::BadAcknowledgement);
                }
                self.withdrawal_outcome(payment, &record.state).map(Ok)
            }
            .await;
            match result {
                Ok(Err(())) => unheld.push(payment),
                Ok(Ok(Some(outcome))) => {
                    held.push(payment);
                    if self
                        .wallet
                        .withdrawal(payment)
                        .and_then(|w| w.outcome.as_ref())
                        != Some(&outcome)
                    {
                        self.wallet.mark_settled(payment, outcome);
                        changed = true;
                    }
                }
                Ok(Ok(None)) => held.push(payment),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        // Valid outcomes must survive reload even when another reply failed.
        // A storage error takes precedence over a per-withdrawal error.
        if changed {
            self.persist().await?;
        }
        Ok((unheld, held, first_error.map_or(Ok(()), Err)))
    }

    /// The withdrawals whose claim is to be handed to their bridge
    /// ([`Self::claim_withdrawal`]), oldest first, after a poll
    /// ([`Self::poll_withdrawals`]) that found `unheld` no longer held: each
    /// claim the bridge has not acknowledged, each to be replaced (expired
    /// or rejected), and each in `unheld`. A claim the poll found held,
    /// under its saved key, is left to stand while its payout is pending;
    /// one it could not ask after is left to the poll's error, since a
    /// claim sent to a bridge that just failed to answer would only fail
    /// again. A recorded payout is never claimed again.
    pub fn withdrawals_to_claim(&self, unheld: &[u64]) -> Vec<u64> {
        self.wallet
            .withdrawals()
            .iter()
            .filter(|w| match &w.outcome {
                Some(WithdrawalOutcome::Recorded { .. }) => false,
                Some(WithdrawalOutcome::Expired | WithdrawalOutcome::Rejected(_)) => true,
                None => !w.claimed() || unheld.contains(&w.payment),
            })
            .map(|w| w.payment)
            .collect()
    }

    /// Bind a reported payout to the coin before making it terminal locally.
    /// Used for both claim acknowledgements and subsequent status polling.
    fn withdrawal_outcome(
        &self,
        payment: u64,
        state: &bridge::ClaimState,
    ) -> Result<Option<WithdrawalOutcome>, Error> {
        if let bridge::ClaimState::PayoutRecorded { payout } = state {
            let key = self
                .wallet
                .withdrawal_key(payment)
                .ok_or(WalletError::NotAWithdrawal)?;
            let withdrawal = self
                .wallet
                .withdrawal(payment)
                .ok_or(WalletError::NotAWithdrawal)?;
            let transfer = self
                .wallet
                .history()
                .get(payment as usize)
                .ok_or(WalletError::NotAWithdrawal)?;
            if hex::decode(&payout.key).ok().as_deref() != Some(key.as_slice())
                || payout.value != transfer.amount.0
            {
                return Err(Error::WrongPayout);
            }
            if hex::decode(&payout.script).ok().as_deref()
                != Some(withdrawal.opening.onchain_script())
            {
                return Err(Error::WrongPayout);
            }
        }
        Ok(outcome_of(state))
    }

    /// The withdrawals made, oldest first, as last known.
    pub fn withdrawals(&self) -> &[Withdrawal] {
        self.wallet.withdrawals()
    }

    /// A client of the Lightning payout service the network's bridge names
    /// now ([`Self::bridge_status`]), to ask the service's terms or an
    /// address's ([`PayoutClient::status`], [`PayoutClient::address`]).
    pub async fn payout_client(&self) -> Result<PayoutClient, Error> {
        Ok(self.withdraw_client()?.payout_client().await?)
    }

    /// A client of the bridge `withdrawal` was made for
    /// ([`Withdrawal::bridge`]): its claim, with the opening and any
    /// withdrawal token, goes there and is asked after there, not to
    /// whatever bridge `withdraw` names now.
    fn bridge_of(&self, withdrawal: &Withdrawal) -> BridgeClient {
        BridgeClient::with_transport(&withdrawal.bridge, self.transport.clone())
    }

    /// A client of the bridge at `withdraw`. Reads the network only, so a
    /// caller can ask the bridge, or the payout service it names
    /// ([`BridgeClient::payout_client`]), without holding the wallet while
    /// it waits.
    pub fn withdraw_client(&self) -> Result<BridgeClient, Error> {
        let url = self
            .network
            .withdraw
            .as_deref()
            .ok_or(Error::MissingConfig(NO_WITHDRAW))?;
        Ok(BridgeClient::with_transport(url, self.transport.clone()))
    }

    /// [`Self::ratchet`] until the sigil lands or `timeout` has been waited,
    /// counting into `waited`; `None` if it had not landed by then. A
    /// validator still behind the proof service counts as not landed yet,
    /// and so does a lookup the proof services were out for
    /// ([`proofs::is_out`]): it is asked again while there is time to wait,
    /// and is the error if they were still out when the time ran out.
    async fn ratchet_until<S, F>(
        &mut self,
        timeout: Duration,
        waited: &mut Duration,
        sleep: &mut S,
    ) -> Result<Option<Ratcheted>, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        loop {
            // A sigil that can no longer land is not replaced while waiting:
            // a gift sweep waits here too, and signs only as prepared.
            let out = match self.ratchet_once().await {
                Ok(RatchetOutcome::Landed(ratcheted)) => return Ok(Some(ratcheted)),
                Ok(RatchetOutcome::NotLanded { .. } | RatchetOutcome::Replaced { .. })
                | Err(Error::Unattested) => None,
                Err(e) if proofs::is_out(&e) => Some(e),
                Err(e) => return Err(e),
            };
            if *waited >= timeout {
                return out.map_or(Ok(None), Err);
            }
            let step = self.poll().min(timeout - *waited);
            sleep(step).await;
            *waited += step;
        }
    }

    async fn checked_publisher(&mut self) -> Result<(PublisherClient, ReceiptKey), Error> {
        let publisher =
            PublisherClient::with_transport(&self.network.publisher, self.transport.clone());
        // The publisher signs the sigil's receipt: under validator
        // sequencing that is the validator.
        let receipt_key = self.network.pinned_publisher().ok_or(Error::MissingConfig(
            "the network's publisher key is required to publish, since the receipt is \
             checked against it: publisher_key under L1 sequencing, validator under \
             validator sequencing, where the validator is the publisher",
        ))?;
        // Asked before anything is signed: a sigil signed for a publisher
        // that will not be sent it would hold every later transition until
        // its anchor aged out.
        if !self.consensus_checked {
            let status = publisher.status().await?;
            self.network
                .consensus
                .same_as(&Consensus {
                    version: status.consensus_version,
                    max_anchor_age: status.max_anchor_age,
                    uniqueness_window: status.uniqueness_window,
                    sequencing: status.sequencing,
                    // Not in the status: the receipt, signed under the
                    // network identity, which hashes them, checks them.
                    nonce: self.network.consensus.nonce,
                    proof_system: self.network.consensus.proof_system,
                })
                .map_err(Error::OtherConsensus)?;
            self.consensus_checked = true;
        }
        Ok((publisher, receipt_key))
    }

    async fn prepare_publication(&mut self) -> Result<Checks, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to publish: the next \
             nullifier has to be proven unspent before it is signed",
        ))?;
        // The catch-up's last step is saved with the sigil signed over it
        // ([`Self::publish_from`]); a step before it whose save fails puts
        // the wallet back as storage holds it.
        let mut saved = self.wallet.clone();
        match self.check_lifetime_uniqueness(&proofs, &mut saved).await {
            Ok(checked) => Ok(checked),
            Err(e) => {
                // If the ledger holds a sigil under the key, the wallet is
                // behind its own account and a retry cannot sign.
                let spent = Self::account_key_published(
                    &proofs,
                    self.wallet.next_nullifier(),
                    self.wallet.anchor(),
                )
                .await;
                Err(if matches!(spent, Ok(true)) {
                    Error::StaleWallet
                } else {
                    e
                })
            }
        }
    }

    /// Finalise the account state: one sigil over it, every pending payment
    /// included, submitted to the publisher.
    ///
    /// A state is signed once. A sigil still pending from an earlier attempt
    /// is resent unchanged; only if the publisher answers that its anchor
    /// has gone stale — no block will ever accept it — does the wallet prove
    /// it dead against the validator's root, drop it, and sign afresh, once. A sigil is persisted before it is
    /// submitted, so whatever the publisher answers a retry resends that
    /// same sigil; any other submit failure leaves it pending. Before it
    /// signs anything the wallet checks the publisher runs its consensus:
    /// the same version, `A` and `B`; a publisher on another, or one that
    /// cannot be asked, leaves the state unsigned.
    ///
    /// A sigil just signed is uploaded in the wallet's backup, where a
    /// backup courier is configured, before it is submitted
    /// ([`Self::back_up`], best effort).
    ///
    /// A fresh signing first proves the next nullifier unspent over the
    /// key's lifetime and moves the wallet onto the root that range reaches,
    /// so the sigil anchors where its exclusion evidence was checked; the
    /// range is kept with the sigil for the ratchet relation. The spec's
    /// payment-flow steps 2 and 3.
    pub async fn publish(&mut self) -> Result<Finalised, Error> {
        self.settle().await?;
        // Coins of a `pay` that never returned are not signed for here.
        self.unmake_interrupted();
        self.publish_with(true).await
    }

    /// [`Self::publish`]; with `sign` false, only a sigil already signed is
    /// submitted. Where `publish` would sign (none is pending, or the
    /// pending one was just proven dead and dropped), this stops with
    /// [`Error::GiftSweepUnsigned`], the state saved unsigned.
    async fn publish_with(&mut self, sign: bool) -> Result<Finalised, Error> {
        self.publish_from(sign, None).await
    }

    /// [`Self::publish_with`]; `replacement` is what a sigil just proven
    /// dead and dropped is signed again over
    /// ([`Self::abandon_dead_finalisation`]).
    async fn publish_from(
        &mut self,
        sign: bool,
        mut replacement: Option<Replacement<P>>,
    ) -> Result<Finalised, Error> {
        let (publisher, receipt_key) = self.checked_publisher().await?;
        let mut resigned = replacement.is_some();
        let mut resubmitted = false;
        let mut checks = None;
        // The wallet as it was with the dead sigil a replacement stands in
        // for, until that replacement is saved.
        let mut replaced: Option<Wallet<P>> = None;
        let (tx, already_published) = loop {
            let mut signed_now = false;
            let tx = match self.wallet.pending_transaction() {
                // An earlier attempt signed this sigil and could not confirm
                // the publisher took it: send exactly that sigil again.
                Some(tx) => {
                    resubmitted = true;
                    tx
                }
                None => {
                    if !sign {
                        return Err(Error::GiftSweepUnsigned);
                    }
                    // A state signed again is signed over what its dead
                    // sigil was replaced under, not asked for anew.
                    let fresh = match replacement.take() {
                        Some(Replacement { checks, signed }) => {
                            replaced = Some(signed);
                            checks
                        }
                        None => self.prepare_publication().await?,
                    };
                    checks = Some(fresh);
                    signed_now = true;
                    self.unsaved_sign = Some(Box::new(
                        replaced.clone().unwrap_or_else(|| self.wallet.clone()),
                    ));
                    let signed = self.wallet.finalise();
                    match signed {
                        Ok(tx) => tx,
                        Err(e) => {
                            self.unsaved_sign = None;
                            if let Some(replaced) = replaced.take() {
                                self.wallet = replaced;
                            }
                            return Err(e.into());
                        }
                    }
                }
            };
            // A failed save may leave a signed pending sigil in memory but
            // not in storage. Every attempt must establish its durability
            // before the publisher can receive it, including retries.
            // A replacement is first saved here, signed: the keyfile goes
            // from the dead sigil to its replacement with no unsigned state
            // between, which a wallet reopened would sign at whatever root
            // a service then named. If that save fails the wallet is put
            // back as the keyfile has it, which is read back to tell: a
            // save can fail after writing, and going back to the dead sigil
            // then would have a retry overwrite the replacement.
            match replaced.take() {
                Some(replaced) => self.persist_or_restore(replaced).await?,
                None => self.persist().await?,
            }
            // Held back, saved, for an owner that backs itself up before
            // the publisher has it (a take-back's escrow account), unless
            // it is the very sigil that backup holds: a sigil signed again
            // below, once its anchor went stale, is held here in turn.
            if let Submission::Only(allowed) = self.submission {
                let sigil = sigil_id(&tx);
                if allowed != Some(sigil) {
                    return Err(Error::SubmissionHeld { sigil });
                }
            }
            // A sigil just signed goes to the backup before the publisher:
            // a wallet restored from a backup without it, once the publisher
            // has it, would sign another under the same key or find the key
            // spent ([`Error::StaleWallet`]). Best effort: an upload that
            // fails does not hold the payment up, and leaves that window
            // open until the next backup.
            if signed_now {
                let _ = self.back_up().await;
            }
            match publisher.submit(&tx).await {
                // The receipt: the promise that consensus will accept this
                // sigil, which preconfirms it.
                Ok(receipt) => {
                    let anchor = self
                        .wallet
                        .pending_prepared()
                        .and_then(|prepared| sigil_anchor(&prepared.statement));
                    if !anchor.is_some_and(|anchor| receipt_key.verify(&tx.sigil, anchor, &receipt))
                    {
                        return Err(Error::InvalidProof(
                            "the receipt does not verify for this sigil under the pinned key \
                             that signs receipts",
                        ));
                    }
                    self.wallet.set_receipt(receipt);
                    break (tx, false);
                }
                // The nullifier is already spent: this sigil landed after
                // an earlier attempt whose answer was lost — unless another
                // copy of the wallet signed and published its own under the
                // key. The publication proof says which, under a root the
                // validator attests.
                Err(e) if e.is_in_ledger() => {
                    let proofs = self.proofs()?.ok_or(Error::MissingConfig(
                        "vrpc, validator and validator_url are required to confirm which sigil \
                         landed under the account's key",
                    ))?;
                    // The first entry bearing the account's tag is ours,
                    // or another copy's ([`Wallet::contest_step`]).
                    let (_, excluded) =
                        pending_statement(&self.wallet).ok_or(Error::NothingPending)?;
                    let wallet = &self.wallet;
                    let listed = proofs
                        .listed(
                            &tx.sigil.nullifier(),
                            |e| wallet.tagged(e),
                            &excluded.anchor,
                        )
                        .await?
                        .settled()?
                        .ok_or(Error::NotOnLedger)?;
                    if let Err(WalletError::NotOurPublication) =
                        wallet.contest_step(&listed.attested_list())
                    {
                        return Err(Error::SpentByAnotherCopy);
                    }
                    break (tx, true);
                }
                Err(e) if e.is_backlogged() => return Err(Error::PublisherBacklogged),
                Err(e) if e.is_conflict() => return Err(Error::PublisherConflict),
                // The publisher is behind the vRPC that signed the anchor.
                // Nothing is wrong with the sigil; it stays pending.
                Err(e) if e.is_unknown_anchor() => return Err(Error::PublisherBehind),
                // The sigil's anchor is older than the ledger's last `A`
                // roots: no block will take it. Prove that, drop it, and
                // sign the same state afresh — once.
                Err(e) if e.is_stale_anchor() && !resigned => {
                    replacement = Some(self.abandon_dead_finalisation().await?);
                    // A caller that does not sign gets the state unsigned
                    // and saved; one that does saves it signed again.
                    if !sign {
                        self.persist().await?;
                    }
                    resigned = true;
                }
                Err(e) => return Err(e.into()),
            }
        };
        let nullifier = tx.sigil.nullifier();
        self.wallet.mark_published(&nullifier);
        self.persist().await?;
        if let Some(checks) = &checks {
            self.emit_ledger_state(checks.ledger_state);
        }
        Ok(Finalised {
            nullifier,
            balance: self.wallet.balance(),
            checks,
            resubmitted,
            already_published,
            resigned,
        })
    }

    /// Hand each payee of the pending sigil its coin pending, through its
    /// courier, once the receipt is held ([`Self::deliver`] with
    /// [`Destination::Courier`]): the prepare proof, the coin's opening, the
    /// sigil and the receipt, from which the payee completes the coin once the
    /// sigil lands. Best effort and kept out of [`Self::publish`], so a slow
    /// courier never holds up a payment; a payment whose courier refused is
    /// marked `DeliveryFailed` and tried again on the next call. `pay`
    /// calls it; a caller that does not wait for the ratchet (the web
    /// wallet's cycle) calls it from its own background work.
    pub async fn deliver_pending(&mut self) {
        if !self.holds_receipt() {
            return;
        }
        let due: Vec<(u64, String)> = self
            .wallet
            .unhanded_pending_payments()
            .filter(|t| self.delivery_due(t.id))
            .filter_map(|t| Some((t.id, t.courier.clone()?)))
            .collect();
        for (id, courier) in due {
            let _ = self.deliver(id, Destination::Courier(courier)).await;
        }
    }

    /// Send completed proofs to configured couriers after ratcheting, even
    /// when the pending handoff was delivered. Failures remain eligible after
    /// reload; callers may invoke this again on their next delivery pass.
    /// Kept outside `ratchet` so deferred callers control upload timing.
    pub async fn deliver_completed(&mut self) -> Vec<(u64, Result<Delivered, Error>)> {
        let due: Vec<_> = self
            .wallet
            .undelivered_payments()
            .filter(|t| self.delivery_due(t.id))
            .filter_map(|t| Some((t.id, t.courier.clone()?)))
            .collect();
        let mut deliveries = Vec::new();
        for (id, courier) in due {
            deliveries.push((id, self.deliver(id, Destination::Courier(courier)).await));
        }
        deliveries
    }

    /// The opaque application data a front end keeps with the wallet: it is
    /// in the keyfile and the backup, and a restore brings it back. The wallet
    /// never reads it.
    pub fn app_data(&self) -> &[u8] {
        self.wallet.app_data()
    }

    /// Replace the application data (at most [`crate::MAX_APP_DATA_BYTES`], else
    /// [`WalletError::AppDataTooLarge`]) and save it, which makes a backup
    /// due like any other change. The backup is encrypted under a key the
    /// seed derives, as is everything in it. Data already held returns once
    /// storage is known to hold it durably ([`Self::ensure_saved`]): after a
    /// save that failed, the running wallet may hold data storage does not,
    /// and a caller that goes ahead on the answer must not be told it is
    /// saved.
    pub async fn set_app_data(&mut self, data: Vec<u8>) -> Result<(), Error> {
        self.settle().await?;
        if data == self.wallet.app_data() {
            return self.ensure_saved().await;
        }
        let before = self.wallet.clone();
        self.wallet.set_app_data(data)?;
        self.persist_or_restore(before).await
    }

    /// Upload the account's backup to the network's backup courier once a
    /// session, and again whenever the wallet has changed since the last
    /// upload: everything the keyfile holds but the seed, encrypted under a
    /// key the seed derives ([`Wallet::seal_backup`]), signed by the seed's
    /// backup key, and replacing the backup held there. A courier keeps a
    /// backup for a year (by default) after its last upload, so the upload a
    /// session starts with keeps an unchanged wallet's backup too. Best
    /// effort and kept out of the payment flows, so a slow courier never
    /// holds a payment up: a frontend calls it after a change and from its
    /// background work, and a failed upload is tried again on the next call.
    ///
    /// The courier replaces only the backup an upload names by hash. Should
    /// it hold another, the wallet reads it and replaces it, once, only if it
    /// is this wallet, an earlier state of it ([`Wallet::precedes`]), or a
    /// backup of this seed in an older format
    /// ([`WalletError::OlderBackup`]); anything else is
    /// [`Error::BackupConflict`].
    ///
    /// What it uploads is the keyfile committed ([`Committed`]), the one
    /// storage holds: never a revision only memory has, nor one storage no
    /// longer holds (a payment a failed save unmade). So it first makes sure
    /// storage is known to hold the wallet as memory has it
    /// ([`Self::ensure_saved`], as every step that waits for a durable save
    /// does): it saves a change not saved yet or whose save failed, or the
    /// payment of an interrupted `pay` that opening unmade in memory, and
    /// saves again, as the same bytes with no new revision, a keyfile storage
    /// reads back that no save that succeeded wrote (one opened, or one
    /// renamed into place by a save that then failed, which a crash can still
    /// lose). It uploads only once a save succeeds, never the keyfile from
    /// before a change memory made, which a restore would bring back; a save
    /// that fails is its error, and nothing is uploaded, so a retry saves
    /// again rather than upload what was only read back. So the backup is
    /// never ahead of the keyfile, which the next session opening it would
    /// refuse as a conflict. The keyfile is read with this service's prover,
    /// whose proofs it holds.
    ///
    /// A backup that is an earlier state of this wallet is replaced only
    /// once this wallet has taken over what of it is not otherwise kept
    /// ([`Self::take_over`]): its pending coins that carry a note, its kept
    /// proofs, the states of its Lightning payments that are further along
    /// there, and the routes of contacts removed here. That change is saved
    /// first, and the backup uploaded is the one of the merged state. The
    /// backup is read even when this session uploaded it last if a contact
    /// was removed since ([`Self::remove_contact`]): the routes it collects
    /// that contact's mailboxes at are in no other place.
    pub async fn back_up(&mut self) -> Result<(), Error> {
        let Some(url) = self.network.backup.clone() else {
            return Ok(());
        };
        self.settle().await?;
        self.ensure_saved().await?;
        if self.backup_too_large {
            return Err(Error::BackupTooLarge);
        }
        let Some(committed) = self.committed.as_ref().filter(|_| self.backup_due) else {
            return Ok(());
        };
        let mut wallet = self.read_keyfile(&committed.keyfile)?;
        let client = self.courier_client(&url)?;
        let key = wallet.backup_key();
        let signing_key = wallet.backup_signing_key();
        let mut backup = wallet.seal_backup(&mut rand::make_rng());
        let mut known = self.backed_up;
        for _ in 0..2 {
            let previous = match known {
                Some(previous) => previous,
                None => match client.backup(&signing_key).await? {
                    None => ZERO_DIGEST,
                    Some(held) => {
                        let earlier = match wallet.open_backup(&held) {
                            Ok(theirs) if theirs == wallet => None,
                            Ok(theirs) if theirs.precedes(&wallet) => Some(Box::new(theirs)),
                            Err(WalletError::OlderBackup) => None,
                            _ => return Err(Error::BackupConflict),
                        };
                        // Saved before anything is uploaded: what is
                        // uploaded is what storage holds. Boxed, so the
                        // backup's future stays small.
                        if let Some(theirs) = earlier
                            && Box::pin(self.take_over(theirs)).await?
                        {
                            let committed = self
                                .committed
                                .as_ref()
                                .expect("a save that succeeded commits its keyfile");
                            wallet = self.read_keyfile(&committed.keyfile)?;
                            backup = wallet.seal_backup(&mut rand::make_rng());
                        }
                        backup_digest(&held)
                    }
                },
            };
            let signature = wallet.sign_backup(client.origin(), &previous, &backup);
            match client
                .put_backup(&key, &previous, &signature, &backup)
                .await
            {
                Ok(()) => {
                    self.backed_up = Some(backup_digest(&backup));
                    self.backup_due = false;
                    return Ok(());
                }
                Err(courier::ClientError::Rejected { status: 409, .. }) => known = None,
                Err(courier::ClientError::Rejected { status: 413, .. }) => {
                    self.backup_too_large = true;
                    return Err(Error::BackupTooLarge);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::BackupConflict)
    }

    /// Take over from `theirs`, a backup this wallet is about to replace,
    /// which opens with this wallet's key and is an earlier state of it
    /// ([`Wallet::precedes`]), what replacing it would otherwise lose: each
    /// pending coin of it that carries a note, and each proof it kept for a
    /// note ([`Wallet::kept_proofs`]). `precedes` does not compare pending
    /// coins, since a wallet rightly drops one that never lands, so a copy
    /// that never took a noted handoff replaces the backup of the copy that
    /// took it; the note is in no other place a restore reads. Each coin goes
    /// through the wallet's pending intake, under the mailbox it was taken
    /// at ([`Wallet::receive_pending_with_note`]): one the wallet holds as
    /// the same candidate, has credited, or no longer opens (an opt-in
    /// `precedes` keeps, so that does not happen to one of an earlier
    /// state) is not taken. One the incoming bounds have no room for stops
    /// the takeover, nothing taken, and the backup is not replaced
    /// ([`Error::BackupAwaitsIncoming`]): its note is in no other place, so
    /// the backup holding it stays until this wallet's pending coins land or
    /// are dropped and the next upload takes it over. A kept proof is taken
    /// while there is room ([`Wallet::take_over_proof`]) and otherwise left
    /// out: it only spares the coin a lookup of its publication, which
    /// completes it, or its payer hands it over again. What was taken is saved
    /// ([`Self::persist_or_restore`]), a failed save being the error, before
    /// the backup is replaced. A candidate of theirs that this wallet holds
    /// as the same candidate but with no note gives it its note, as the
    /// pending intake does for any duplicate handoff, under the same
    /// capacity rule; one held with another note keeps its own. Ordinary pending coins are not taken over:
    /// one the other copy holds reaches this one from its payer, who hands
    /// it over again. A Lightning payment both hold that is further along
    /// there takes that state ([`take_over_lightning`]): `precedes` does not
    /// compare payment states, so a copy that never learnt a payment was paid
    /// would otherwise replace the only backup of its preimage. A contact
    /// removed here takes over the routes theirs collects its mailboxes at
    /// ([`Wallet::take_over_removed_routes`]), each for the mailboxes theirs
    /// collects there alone, so a mailbox issued later is never shown to a
    /// courier it was not advertised at: `precedes` does not compare
    /// them, since no copy can tell from its own state that it knew every
    /// route another copy told the contact, so the removing copy would
    /// otherwise stop collecting where the contact was last told to post.
    /// True if anything was taken.
    async fn take_over(&mut self, theirs: Box<Wallet<P>>) -> Result<bool, Error> {
        let before = self.wallet.clone();
        let mut taken = false;
        for incoming in theirs.incoming().iter().filter(|i| i.note.is_some()) {
            match self.wallet.receive_pending_with_note(
                incoming.pending.clone(),
                incoming.posted_at,
                incoming.note.clone(),
                incoming.noted_at,
            ) {
                // Newly kept, or held here with no note and given theirs.
                Ok(new) => taken |= new,
                // No room is no answer: replacing the backup would lose the
                // note, so it stays until there is room.
                Err(WalletError::IncomingFull) => {
                    self.wallet = before;
                    return Err(Error::BackupAwaitsIncoming);
                }
                // Refused for what it is: credited here, no longer opening.
                Err(_) => {}
            }
        }
        for proof in theirs.kept_proofs() {
            taken |= self.wallet.take_over_proof(proof.clone());
        }
        for payment in theirs.lightning_payments() {
            taken |= take_over_lightning(&mut self.wallet, payment);
        }
        taken |= self
            .wallet
            .take_over_removed_routes(&theirs, self.network.courier.as_deref());
        if taken {
            self.persist_or_restore(before).await?;
        }
        Ok(taken)
    }

    /// Prove the next nullifier unspent over the whole lifetime of the
    /// wallet's current key — from the account's anchor to the tip — and
    /// catch the wallet up onto the attested root the range reaches
    /// ([`Self::catch_up`]). The range's last tile is the current window's
    /// own non-inclusion, so this is also the window check. Tiles come from
    /// whichever proof service has them ([`Proofs::range_page`]).
    ///
    /// The range is taken a page of at most [`Self::range_page_tiles`]
    /// tiles at a time, so that a range of any length arrives in responses
    /// of bounded size. Each page starts at the account's anchor as the
    /// last one left it, is verified there under its attested root, and is
    /// caught up onto before the next is asked for. A full page ends where
    /// its last tile is the newest block, which may be behind the ledger
    /// state the wallet holds; the catch-up chains it either way. A page
    /// with fewer tiles ends at a service's tip that extends the ledger
    /// state, and is the last. A full page ends on the history of the
    /// ledger state, behind it or past it, or its service is passed over
    /// for the next ([`Proofs::range_page`]). A full page that does not
    /// move the anchor is refused, so a service cannot keep the wallet
    /// asking.
    ///
    /// The wallet is saved after each Exclude step but the catch-up's
    /// last, and after each full page, so a step or page that fails later
    /// leaves storage, and a reopened wallet, at the step reached. `saved`
    /// is the wallet as of the last of those saves, or as it was when
    /// called: a save that fails, with storage holding another keyfile, puts
    /// the wallet back to it ([`Self::persist_or_restore`]), so the wallet
    /// in memory is never further on than storage after a failed save. The
    /// last step is left to the caller to save, and to put back to `saved`
    /// if that save fails.
    async fn check_lifetime_uniqueness(
        &mut self,
        proofs: &Proofs,
        saved: &mut Wallet<P>,
    ) -> Result<Checks, Error> {
        let uniqueness_window = self.network.consensus.uniqueness_window;
        let held = self.wallet.ledger_state();
        let nullifier = self.wallet.next_nullifier();
        let mut tiles = 0;
        let mut advanced = None;
        let mut first = true;
        loop {
            let anchor = self.wallet.anchor();
            let page = proofs
                .range_page(
                    &nullifier,
                    &anchor,
                    &self.wallet.ledger(),
                    self.range_page_tiles,
                    uniqueness_window,
                )
                .await?;
            self.wallet.verify_lifetime_uniqueness(
                &page.range,
                &page.attested,
                uniqueness_window,
            )?;
            // The range ends at the root the validator attested; the sigil
            // anchors there.
            let advance = self
                .catch_up(proofs, &page.range, Some(&page.onto), Some(saved))
                .await?;
            if let LedgerStateAdvance::Advanced { via, .. } = advance {
                advanced = Some(via);
            }
            // A page after the first opens with the tile the last ended on.
            let range = &page.range.range;
            let repeated = !first
                && range
                    .tiles
                    .first()
                    .is_some_and(|tile| tile.block.ordinal == range.anchor_block.ordinal);
            tiles += range.tiles.len() - usize::from(repeated);
            first = false;
            if page.last {
                let now = self.wallet.ledger_state();
                return Ok(Checks {
                    ledger_state: match advanced {
                        Some(via) if now != held => LedgerStateAdvance::Advanced { to: now, via },
                        _ => LedgerStateAdvance::Unchanged,
                    },
                    tip_height: page.range.tip_height,
                    tiles,
                    via: page.via,
                });
            }
            if self.wallet.anchor() == anchor {
                return Err(Error::InvalidProof(
                    "a full page of a lifetime range does not move the account's anchor",
                ));
            }
            self.persist_catch_up(saved).await?;
        }
    }

    /// Save a step of a catch-up ([`Self::check_lifetime_uniqueness`]):
    /// `saved` is the wallet as of the last save storage holds, which the
    /// wallet is put back to if this save fails and storage holds another
    /// keyfile ([`Self::persist_or_restore`]), and which becomes the wallet
    /// as saved here once it succeeds.
    async fn persist_catch_up(&mut self, saved: &mut Wallet<P>) -> Result<(), Error> {
        self.persist_or_restore(saved.clone()).await?;
        saved.clone_from(&self.wallet);
        Ok(())
    }

    /// The most tiles the wallet takes in one page of a lifetime range
    /// ([`Self::check_lifetime_uniqueness`]).
    pub fn range_page_tiles(&self) -> NonZeroU32 {
        self.range_page_tiles
    }

    /// Set the most tiles the wallet takes in one page of a lifetime range,
    /// [`RANGE_PAGE_TILES`] unless set. A page that opens with the tile at
    /// the account's anchor moves it one tile less than it holds, so a page
    /// holds at least two.
    pub fn set_range_page_tiles(&mut self, tiles: u32) {
        self.range_page_tiles = NonZeroU32::new(tiles.max(2)).expect("at least two");
    }

    /// Catch the account up to the end of `range`, a verified lifetime
    /// range for its current key from its anchor: Exclude steps
    /// ([`Wallet::exclude`]) of at most [`EXCLUSION_TILES`] tiles each. Each
    /// step but the last ends at the ledger its last tile is the newest of
    /// ([`BlockCommitment::ledger`]), over a range to that ledger the
    /// services serve, which opens its tiles under it; the last takes
    /// `range`'s own tiles. `onto` places the range's end against the
    /// ledger state held, verified: the last step is chained by it while
    /// the steps before have left the ledger state where it was (each kept
    /// within it), so the services are not asked for the same proof twice.
    /// Any other step, and the last of a range given none, is chained by
    /// [`Self::chain_onto`], which places a ledger behind the ledger state
    /// within it. With `saved`, the wallet as storage last held it, the
    /// wallet is saved after each step but the last, which its caller
    /// saves, so a step that fails leaves storage at the last step made
    /// ([`Self::persist_catch_up`]).
    ///
    /// [`BlockCommitment::ledger`]: glass_core::ledger::BlockCommitment::ledger
    async fn catch_up(
        &mut self,
        proofs: &Proofs,
        range: &RangeNonInclusionResponse,
        onto: Option<&Onto>,
        mut saved: Option<&mut Wallet<P>>,
    ) -> Result<LedgerStateAdvance, Error> {
        let tiles = &range.range.tiles;
        let held = self.wallet.ledger_state();
        let to = tiles
            .last()
            .expect("a verified range has tiles")
            .block
            .ledger();
        // An account already at the range's end has nothing to move.
        if self.wallet.anchor() == StateRoot::of(&to) && held == StateRoot::of(&to) {
            return Ok(LedgerStateAdvance::Unchanged);
        }
        let nullifier = self.wallet.next_nullifier();
        let uniqueness_window = self.network.consensus.uniqueness_window;
        let mut start = 0;
        while tiles.len() - start > EXCLUSION_TILES {
            let to = tiles[start + EXCLUSION_TILES - 1].block.ledger();
            self.exclude_step(proofs, &nullifier, to, uniqueness_window)
                .await?;
            start += EXCLUSION_TILES;
            // Each step is saved as it is made: a step that fails later, or
            // a reload, then loses none of those before it.
            if let Some(saved) = saved.as_deref_mut() {
                self.persist_catch_up(saved).await?;
            }
        }
        let carried = match onto {
            _ if self.wallet.ledger_state() != held => None,
            Some(Onto::Extends { proof, via }) => {
                Some((relations::Chain::Extends(proof.clone()), Some(*via)))
            }
            Some(Onto::Within { proof, via }) => {
                Some((relations::Chain::Within(proof.clone()), Some(*via)))
            }
            Some(Onto::Held) | None => None,
        };
        let (chain, via) = match carried {
            Some(carried) => carried,
            None => {
                let newest = &tiles.last().expect("a verified range has tiles").block;
                self.chain_onto(proofs, newest).await?
            }
        };
        self.wallet.exclude(to, &tiles[start..], chain)?;
        // A chain derived here is of the ledger state over itself. A range
        // ending behind the ledger state leaves it where it was.
        let now = self.wallet.ledger_state();
        Ok(match via {
            Some(via) if now != held => LedgerStateAdvance::Advanced { to: now, via },
            _ => LedgerStateAdvance::Unchanged,
        })
    }

    /// An Exclude step of a catch-up ([`Self::catch_up`]) from the account's
    /// anchor to the ledger `to`, the newest of the step's last tile, over
    /// the range to it the services serve.
    async fn exclude_step(
        &mut self,
        proofs: &Proofs,
        nullifier: &Nullifier,
        to: LedgerRef,
        uniqueness_window: u32,
    ) -> Result<(), Error> {
        let (anchor, end) = (self.wallet.anchor(), StateRoot::of(&to));
        // The served range covers the anchor's own block too. On a grid
        // boundary this adds a tile before the three that advance it.
        let anchor_tile = |step: &RangeNonInclusionResponse| {
            usize::from(
                step.range
                    .tiles
                    .first()
                    .is_some_and(|tile| tile.block.ordinal == step.range.anchor_block.ordinal),
            )
        };
        let (step, _) = proofs
            .range_as_of(nullifier, &anchor, &end, |step| {
                step.root == end
                    && step.range.tiles.len() <= EXCLUSION_TILES + anchor_tile(step)
                    && step.verify(nullifier, &anchor, uniqueness_window)
            })
            .await?;
        let newest = &step
            .range
            .tiles
            .last()
            .expect("a verified range has tiles")
            .block;
        let (chain, _) = self.chain_onto(proofs, newest).await?;
        self.wallet
            .exclude(to, &step.range.tiles[anchor_tile(&step)..], chain)?;
        Ok(())
    }

    /// [`Self::chain_to`] the ledger `newest` is the newest block of, with
    /// the service that served it. When that ledger is the ledger state, the
    /// chain is derived from `newest`'s opening, and no service is asked or
    /// named.
    async fn chain_onto(
        &self,
        proofs: &Proofs,
        newest: &BlockCommitment,
    ) -> Result<(relations::Chain, Option<Source>), Error> {
        let to = newest.ledger();
        if self.wallet.ledger() == to
            && let Some(proof) = History::reflexive_extension(&newest.history_proof, &newest.leaf())
        {
            return Ok((relations::Chain::Extends(proof), None));
        }
        let (chain, via) = self.chain_to(proofs, &to).await?;
        Ok((chain, Some(via)))
    }

    /// How the ledger `to` sits against the wallet's ledger state, by a
    /// consistency proof from the older to the newer, from whichever service
    /// has it ([`Proofs::consistency`]): the order an Exclude step or a
    /// receive merges the two in.
    async fn chain_to(
        &self,
        proofs: &Proofs,
        to: &LedgerRef,
    ) -> Result<(relations::Chain, Source), Error> {
        let held = self.wallet.ledger();
        if held.n <= to.n {
            let (proof, via) = proofs
                .consistency(&StateRoot::of(&held), &StateRoot::of(to))
                .await?;
            Ok((relations::Chain::Extends(proof), via))
        } else {
            let (proof, via) = proofs
                .consistency(&StateRoot::of(to), &StateRoot::of(&held))
                .await?;
            Ok((relations::Chain::Within(proof), via))
        }
    }

    /// Prove the pending sigil can never land and drop it
    /// ([`Wallet::abandon_dead_finalisation`]): its expiry evidence, the
    /// payee's (`docs/shielded-csv-sigil-mac.md` §10 item 12), under a root
    /// the validator attests ([`Proofs::candidate_expiry`]). None to be had
    /// is [`Error::Pruned`], and the sigil is kept.
    ///
    /// The wallet is left caught up on a root the publisher will take
    /// ([`Self::replacement_range`]), over the account's lifetime range to
    /// it, verified here ([`Self::catch_up`]); the state is signed again
    /// there. Asking again ([`Self::check_lifetime_uniqueness`]) could end
    /// at another service's newer root, and give up the choice just made.
    /// Nothing is saved here: the caller saves once the state is signed
    /// again, or as it is if it does not sign ([`Self::publish_with`]).
    async fn abandon_dead_finalisation(&mut self) -> Result<Replacement<P>, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "the pending finalisation's anchor has gone stale; vrpc, validator and \
             validator_url are required to prove it can no longer land before re-signing",
        ))?;
        let sigil = *self.wallet.pending_sigil().ok_or(Error::NothingPending)?;
        let nullifier = sigil.nullifier();
        let (entry, _) = pending_statement(&self.wallet).ok_or(Error::NothingPending)?;
        let anchor = (self.wallet.pending_prepared())
            .and_then(|prepared| sigil_anchor(&prepared.statement))
            .ok_or(Error::NothingPending)?;
        let uniqueness_window = self.network.consensus.uniqueness_window;
        let CandidateExpiry::Expired(expiry) = proofs
            .candidate_expiry(
                &nullifier,
                &entry,
                StateRoot::of(anchor),
                self.network.consensus,
            )
            .await?
        else {
            return Err(Error::Pruned(
                "no service holds the pending sigil's expiry evidence",
            ));
        };
        let (expiry, expired_under) = *expiry;
        let account_anchor = self.wallet.anchor();
        let replacement = self
            .replacement_range(&proofs, &nullifier, &account_anchor)
            .await?;
        let (lifetime, attested, via) = (replacement.range, replacement.attested, replacement.via);
        let tip = attested.root();
        self.wallet
            .verify_lifetime_uniqueness(&lifetime, &attested, uniqueness_window)?;
        // Every request a catch-up of one step needs is made before the
        // wallet changes, so a caller that stops waiting on one leaves the
        // signed sigil as it was saved.
        let held = self.wallet.ledger_state();
        let onto_tip = if held == tip {
            Onto::Held
        } else {
            let (proof, via) = proofs.consistency(&held, &tip).await?;
            Onto::Extends { proof, via }
        };
        let signed = self.wallet.clone();
        let abandoned =
            self.wallet
                .abandon_dead_finalisation(&expired_under, &expiry, &self.network.consensus);
        // The state is signed again at the tip, caught up onto it.
        let replaced = match abandoned {
            // Nothing is saved before the state is signed again.
            Ok(()) => {
                self.catch_up(&proofs, &lifetime, Some(&onto_tip), None)
                    .await
            }
            Err(e) => Err(e.into()),
        };
        let advance = match replaced {
            Ok(advance) => advance,
            Err(e) => {
                self.wallet = signed;
                return Err(e);
            }
        };
        let checks = Checks {
            ledger_state: advance,
            tip_height: lifetime.tip_height,
            tiles: lifetime.range.tiles.len(),
            via,
        };
        Ok(Replacement { checks, signed })
    }

    /// The account's lifetime range from `anchor` its dead sigil's state is
    /// signed again at the end of. The replacement has to be anchored among
    /// the publisher's last `A` roots, its tip included: a service behind
    /// the publisher may end at a root that has left them, and one ahead of
    /// it at a root it has not reached, which it would refuse until it has.
    /// So the publisher is asked for its root. Of the services' ranges to
    /// their tips, verified and furthest first, the first is taken that ends
    /// at a root the publisher's extends by fewer than `A` blocks, by a
    /// verified consistency proof. If none does, a range ending at the
    /// publisher's root itself is asked for, that root attested by the
    /// validator. The publisher's root is its word, and only ever picks a
    /// root the validator attests. Without it, or if no such range is to be
    /// had, the furthest is taken, which a publisher behind it accepts once
    /// it has caught up.
    async fn replacement_range(
        &self,
        proofs: &Proofs,
        nullifier: &Nullifier,
        anchor: &StateRoot,
    ) -> Result<proofs::VerifiedRange, Error> {
        let age = u64::from(self.network.consensus.max_anchor_age);
        let uniqueness_window = self.network.consensus.uniqueness_window;
        let to_tips = proofs
            .ranges_to_tips(nullifier, anchor, uniqueness_window)
            .await;
        let publisher =
            PublisherClient::with_transport(&self.network.publisher, self.transport.clone());
        let admitting = publisher
            .status()
            .await
            .ok()
            .and_then(|status| status.root());
        let Some(admitting) = admitting else {
            return Ok(to_tips?.swap_remove(0));
        };
        let mut to_tips = to_tips.unwrap_or_else(|_| Vec::new());
        let mut chosen = None;
        for (i, candidate) in to_tips.iter().enumerate() {
            let root = candidate.attested.root();
            let admitted = root == admitting
                || matches!(
                    proofs.consistency_within(&root, &admitting, age).await,
                    Ok(Some((chain, _))) if History::verified_extension(
                        &admitting.digest(),
                        &root.digest(),
                        &chain,
                    )
                    .is_some_and(|gap| gap < age)
                );
            if admitted {
                chosen = Some(i);
                break;
            }
        }
        if let Some(chosen) = chosen {
            return Ok(to_tips.swap_remove(chosen));
        }
        match proofs
            .range_to(nullifier, anchor, &admitting, uniqueness_window)
            .await
        {
            Ok(range) => Ok(range),
            Err(_) if !to_tips.is_empty() => Ok(to_tips.swap_remove(0)),
            Err(e) => Err(e),
        }
    }

    /// Ratchet on the pending finalisation's publication: a verified
    /// inclusion proof for its nullifier, from the vRPC's window or the
    /// archive's full history, the validator's attestation of the root it
    /// verifies under, and a consistency proof from the wallet's
    /// ledger state to the publication root. The account anchors there and
    /// the coins it sent take that root as their time, so the wallet is
    /// persisted; the payments are confirmed.
    ///
    /// A sigil not on the ledger yet is no error: the result says how many
    /// more blocks it can still land in before its anchor falls out of the
    /// ledger's last `A` roots.
    ///
    /// Once it has, no block will take the sigil, whether or not the
    /// publisher gave a receipt for it, and the account would stay pending
    /// for ever: every send, receipt and ledger update refused. So the
    /// sigil is then replaced here, as [`Self::publish`] replaces one the
    /// publisher refuses as stale: proven dead by a lifetime range from its
    /// own anchor to a root the pinned validator attests, at least `A` blocks
    /// on ([`Self::abandon_dead_finalisation`]), dropped, and the same state
    /// signed again at that root, saved and submitted
    /// ([`RatchetOutcome::Replaced`]). The countdown reaching zero is a
    /// service's word and only prompts the attempt: without that evidence
    /// the sigil stays as it is, and the result is `NotLanded` with no
    /// blocks left, as it is if the publisher cannot be asked. A replacement
    /// saved and then not taken by the publisher is the error it gave; it
    /// stays pending, and `publish` submits it again.
    pub async fn ratchet(&mut self) -> Result<RatchetOutcome, Error> {
        self.settle().await?;
        let outcome = self.ratchet_once().await?;
        if !matches!(
            outcome,
            RatchetOutcome::NotLanded {
                blocks_until_stale: 0
            }
        ) {
            return Ok(outcome);
        }
        // The publisher is asked for its consensus before the sigil is
        // dropped, so that nothing but the signing and its save stand
        // between dropping it and holding its replacement. Asked now, not
        // taken from an earlier answer this session: a publisher that has
        // gone away since would leave the replacement saved and unsent, and
        // the sigil and receipt it stands for dropped.
        self.consensus_checked = false;
        if self.checked_publisher().await.is_err() {
            return Ok(outcome);
        }
        let Ok(replacement) = self.abandon_dead_finalisation().await else {
            return Ok(outcome);
        };
        let finalised = self.publish_from(true, Some(replacement)).await?;
        Ok(RatchetOutcome::Replaced {
            nullifier: finalised.nullifier,
        })
    }

    /// [`Self::ratchet`] without replacing a sigil that can no longer land.
    pub async fn ratchet_once(&mut self) -> Result<RatchetOutcome, Error> {
        self.settle().await?;
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to ratchet",
        ))?;
        match self.ratchet_with(&proofs).await {
            Ok(ratcheted) => Ok(RatchetOutcome::Landed(ratcheted)),
            // A list no longer retained from the excluded anchor shows no
            // landing either; only expiry evidence drops the sigil.
            Err(Error::NotOnLedger | Error::Pruned(_)) => {
                let anchor = (self.wallet.pending_prepared())
                    .and_then(|prepared| sigil_anchor(&prepared.statement))
                    .map(StateRoot::of)
                    .expect("a pending sigil is kept with its statement");
                // The countdown needs no more than `A` blocks counted, so
                // that is all it asks a proof for: one to a tip far past
                // the anchor is as long as the gap, and failing to hold it
                // would fail a caller that only wants to know whether to
                // publish again. A refusal says the anchor is stale. It is
                // a service's word, which is enough for a countdown;
                // replacing the signed sigil proves it dead
                // ([`Self::publish`]).
                let age = u64::from(self.network.consensus.max_anchor_age);
                let since_anchor = match proofs.age_up_to(&anchor, age).await {
                    Ok(elapsed) => elapsed,
                    // No tip past our anchor gives no elapsed-block count.
                    Err(Error::Pruned(_)) => 0,
                    Err(e) => return Err(e),
                };
                Ok(RatchetOutcome::NotLanded {
                    blocks_until_stale: age.saturating_sub(since_anchor),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Bring the trusted ledger state up to a current root attested by the
    /// validator: a catch-up, Exclude steps over a lifetime range for the
    /// current key from the account's anchor ([`Self::catch_up`]). Refused
    /// while a finalisation awaits its ratchet, which moves the ledger state
    /// itself.
    pub async fn update_ledger_state(&mut self) -> Result<LedgerStateAdvance, Error> {
        self.settle().await?;
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to update the ledger state",
        ))?;
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        let mut saved = self.wallet.clone();
        let advance = self
            .check_lifetime_uniqueness(&proofs, &mut saved)
            .await?
            .ledger_state;
        // Whatever storage is not known to hold is saved: the catch-up's
        // last step, and one an earlier call made and could not save when
        // storage could not be read back to tell. A save that fails with
        // storage holding another keyfile puts the wallet back to what it
        // holds, so a retry makes those steps again rather than finding
        // nothing to do and leaving them unsaved. A keyfile storage read
        // back after a save that failed (written, then not made durable) is
        // saved again as the same bytes, with no new revision, so success is
        // not reported for an anchor a crash could still lose.
        self.save_unsaved(saved, true).await?;
        self.refresh_publications_with(&proofs, false).await?;
        self.emit_ledger_state(advance);
        Ok(advance)
    }

    /// Refresh DA links and complete incoming coins without asking the
    /// proof services for the account's unpublished nullifier.
    pub async fn refresh_publications(&mut self) -> Result<(), Error> {
        self.settle().await?;
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to refresh publications",
        ))?;
        self.refresh_publications_with(&proofs, false).await
    }

    async fn refresh_publications_with(
        &mut self,
        proofs: &Proofs,
        anchor_changed: bool,
    ) -> Result<(), Error> {
        let refreshed = self.link_landed_publications(proofs).await;
        if anchor_changed || refreshed == PublicationRefresh::Linked {
            self.persist().await?;
        } else if refreshed == PublicationRefresh::Attempted {
            self.persist_metadata().await?;
        }
        // Pending incoming coins whose sigil has landed since.
        self.complete_incoming().await?;
        Ok(())
    }

    /// Under validator sequencing a payment is ratcheted on before its
    /// block reaches the DA layer, so the ratchet finds no transaction to
    /// link it to ([`Transfer::txid`]), and a coin is usually received
    /// before its sender's block does, so the receipt finds none either.
    /// Each publication refresh checks a bounded rotating set of settled
    /// transfers, sent payments by their sigil's nullifier and received coins by
    /// their time ([`Transfer::anchor`]), and links them once the batch
    /// carrying the block has landed and the node indexed it. Best effort,
    /// like the lookups at the ratchet and at receipt. Retry-only progress is
    /// saved locally without scheduling a backup. Only unlinked transfers
    /// whose backoff permits another attempt are queried. An index miss is not
    /// evidence of orphaning; the archive is also tried and saved links survive.
    /// The node already learnt the nullifiers at the ratchet.
    async fn link_landed_publications(&mut self, proofs: &Proofs) -> PublicationRefresh {
        if self.network.consensus.sequencing != Sequencing::Validator {
            return PublicationRefresh::Unchanged;
        }
        let candidates: Vec<PublicationKey> = {
            let mut seen = HashSet::new();
            self.wallet
                .history()
                .iter()
                .filter(|t| t.txid.is_none())
                .filter_map(|t| match t.direction {
                    Direction::Sent
                        if t.confirmation == crate::history::Confirmation::Confirmed =>
                    {
                        t.nullifier.map(PublicationKey::Sent)
                    }
                    Direction::Sent => None,
                    Direction::Received => t.anchor.map(|a| PublicationKey::Received(a.0)),
                })
                .filter(|key| seen.insert(*key))
                .collect()
        };
        let count = candidates.len();
        let start = self
            .wallet
            .publication_cursor()
            .checked_rem(count as u64)
            .unwrap_or(0) as usize;
        let now = self.now();
        let mut attempted = 0;
        let mut refreshed = PublicationRefresh::Unchanged;
        for offset in 0..count {
            let index = (start + offset) % count;
            let key = candidates[index];
            if !self.wallet.publication_lookup_due(key, now) {
                continue;
            }
            // Keep failed attempts too: index misses and ambiguous carriers
            // must not produce indefinite per-second requests, including
            // after another tab saves a newer ledger root and we reopen.
            self.wallet.record_publication_lookup(key, now);
            if refreshed == PublicationRefresh::Unchanged {
                refreshed = PublicationRefresh::Attempted;
            }
            self.wallet
                .set_publication_cursor(((index + 1) % count) as u64);
            match key {
                PublicationKey::Sent(nullifier) => {
                    let anchor = self.wallet.history().iter().find_map(|transfer| {
                        (transfer.direction == Direction::Sent
                            && transfer.nullifier == Some(nullifier))
                        .then_some(transfer.anchor)
                        .flatten()
                    });
                    if let Some(txid) = proofs.publication_link(&nullifier, anchor.as_ref()).await {
                        self.wallet.link_publication(&nullifier, &txid);
                        refreshed = PublicationRefresh::Linked;
                    }
                }
                PublicationKey::Received(anchor) => {
                    if let Some(txid) = proofs.block_link(&StateRoot(anchor)).await {
                        self.wallet.link_received(&StateRoot(anchor), &txid);
                        refreshed = PublicationRefresh::Linked;
                    }
                }
            }
            attempted += 1;
            if attempted == LINKS_PER_UPDATE {
                break;
            }
        }
        refreshed
    }

    async fn ratchet_with(&mut self, proofs: &Proofs) -> Result<Ratcheted, Error> {
        let sigil = *self.wallet.pending_sigil().ok_or(Error::NothingPending)?;
        let nullifier = sigil.nullifier();
        self.watch(proofs).await?.ok_or(Error::NotOnLedger)?;
        let (entry, excluded) = pending_statement(&self.wallet).ok_or(Error::NothingPending)?;
        let located = proofs
            .locate(&nullifier, &entry, &excluded.anchor)
            .await?
            .settled()?
            .ok_or(Error::NotOnLedger)?;
        let published_at = located.attested.root();
        let (prefix, _) = proofs
            .consistency(&StateRoot::of(&excluded.anchor), &published_at)
            .await?;
        let landing = located.landing(prefix);
        // The landing passes `next` under a root the pinned validator
        // attested: its payments are L2-confirmed, under either sequencing.
        // Kept even if the ratchet below fails. A save that fails takes the
        // mark back, so the next ratchet records and saves it again.
        let statement = self
            .wallet
            .pending_prepared()
            .ok_or(Error::NothingPending)?
            .statement;
        let unconfirmed = self.wallet.clone();
        if next(
            &statement,
            &landing,
            self.wallet.prover().uniqueness_window(),
        )
        .is_ok()
            && self.wallet.mark_l2_confirmed(&nullifier)
        {
            self.persist_or_restore(unconfirmed).await?;
        }
        self.wallet.ratchet(&landing, &located.attested)?;
        if let Some(txid) = proofs
            .publication_link(&nullifier, Some(&published_at))
            .await
        {
            self.wallet.link_publication(&nullifier, &txid);
        }
        self.persist().await?;
        // Every coin the sigil finalised is timed at the root the account
        // now anchors at. The payments handed over pending stay delivered.
        let confirmed = self.payments_under(nullifier);
        for transfer in &confirmed {
            self.emit(Event::PaymentConfirmed(transfer.clone()));
        }
        Ok(Ratcheted {
            nullifier,
            publication: Publication {
                via: Source::Vrpc,
                height: located.inclusion.block.height,
                tip_height: None,
            },
            anchored_at: published_at,
            confirmed,
        })
    }

    /// The watcher of the pending sigil (`docs/shielded-csv-sigil-mac.md`
    /// §7): where it landed ([`Proofs::locate`]), `None` while it has not.
    /// When it landed first on the excluded point its prepare proof states,
    /// nothing else is done. Otherwise the account runs the steps
    /// [`Wallet::contest_step`] gives — Disprove and Exclude, alternating —
    /// saving after each, then prepares the same sigil again, and hands each
    /// payment of the sigil that went by courier over again, now with the
    /// newer prepare proof ([`Self::deliver`]). A coin handed over another
    /// way is not sent again.
    async fn watch(&mut self, proofs: &Proofs) -> Result<Option<WatchList>, Error> {
        let sigil = *self.wallet.pending_sigil().ok_or(Error::NothingPending)?;
        let nullifier = sigil.nullifier();
        let (_, excluded) = pending_statement(&self.wallet).ok_or(Error::NothingPending)?;
        let wallet = &self.wallet;
        let Some(listed) = proofs
            .listed(&nullifier, |e| wallet.tagged(e), &excluded.anchor)
            .await?
            .settled()?
        else {
            return Ok(None);
        };
        let list = listed.attested_list();
        let uniqueness_window = self.network.consensus.uniqueness_window;
        let mut prepared = false;
        loop {
            match self.wallet.contest_step(&list)? {
                ContestStep::Idle => break,
                ContestStep::Exclude { through } => {
                    let anchor = self.wallet.ledger();
                    let (to, tiles) = proofs
                        .exclusion_tiles(&nullifier, &anchor, through, uniqueness_window)
                        .await?;
                    let newest = &tiles.last().expect("one tile at least").block;
                    let (chain, _) = self.chain_onto(proofs, newest).await?;
                    self.wallet.contest(Contest::Exclude {
                        to,
                        tiles: &tiles,
                        chain,
                    })?;
                }
                ContestStep::Disprove(step) => self.wallet.contest(Contest::Disprove(&step))?,
                ContestStep::Prepare => {
                    self.wallet.contest(Contest::Prepare)?;
                    prepared = true;
                }
            }
            self.persist().await?;
        }
        if prepared {
            let again: Vec<(u64, String)> = self
                .wallet
                .history()
                .iter()
                .filter(|t| t.direction == Direction::Sent && t.nullifier == Some(nullifier))
                .filter_map(|t| Some((t.id, t.courier.clone()?)))
                .collect();
            for (id, courier) in again {
                let _ = self.deliver(id, Destination::Courier(courier)).await;
            }
        }
        Ok(Some(listed))
    }

    /// Hand sent payment `payment`'s coin over: the spec's payment-flow step
    /// 4. While the payment's sigil is pending with its receipt held, the
    /// coin goes pending ([`Wallet::pending_coin`]) and the payee completes
    /// its proof once the sigil lands; once the account has ratcheted on
    /// that sigil, the whole proof goes ([`Wallet::coin_proof`]). The
    /// payment is marked delivered — or, when a courier does not take it,
    /// `DeliveryFailed`, which [`Self::deliver_pending`] retries for a
    /// pending coin. Completed proofs remain eligible for
    /// [`Self::deliver_completed`] after failure. A delivered payment can be
    /// delivered again.
    pub async fn deliver(
        &mut self,
        payment: u64,
        destination: Destination,
    ) -> Result<Delivered, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        let handoff = self.wallet.handoff(
            &transfer.coin_code(),
            self.network.consensus.uniqueness_window,
        )?;
        let delivered = match destination {
            Destination::Courier(url) => {
                let opening = transfer
                    .recipient_opening
                    .ok_or(Error::NoOpening(payment))?;
                let sender = transfer
                    .sender_card
                    .map(|index| self.wallet.mailbox_key(index));
                let note = self.wallet.note(&transfer.coin).map(<[u8]>::to_vec);
                let message =
                    handoff_message(handoff.clone(), self.attached_card(&transfer)?, note);
                let posted = self
                    .delivery_client(&url)?
                    .send(&opening, sender.as_ref(), &message)
                    .await;
                match posted {
                    Ok(_) => Delivered::Courier,
                    Err(e) => {
                        self.record_refusal(payment, &e);
                        self.record_delivery(payment, false).await?;
                        return Err(e.into());
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            Destination::File(path) => {
                let sealed = self.seal_handoff(&transfer, handoff)?;
                std::fs::write(&path, sealed.to_string()).map_err(Error::Io)?;
                Delivered::File(path)
            }
            Destination::FileDownload => {
                Delivered::Download(self.seal_handoff(&transfer, handoff)?)
            }
            Destination::Manual => return Err(Error::NoDestination),
        };
        self.record_delivery(payment, true).await?;
        Ok(delivered)
    }

    fn record_refusal(&mut self, payment: u64, error: &courier::ClientError) {
        let full = error.is_mailbox_full();
        if !full && !error.is_rate_limited() {
            return;
        }
        let last = self.refused.get(&payment);
        let refusals = last.map_or(0, |r| r.refusals) + 1;
        let refusal = Refusal {
            // A rate limit does not say whether the mailbox has room yet.
            mailbox_full: full || last.is_some_and(|r| r.mailbox_full),
            refusals,
            due: self.now().map(|now| now + Refusal::backoff(refusals)),
        };
        self.refused.insert(payment, refusal);
    }

    /// Note that a shared delivery attempt for `payment` failed, so later
    /// passes try it after the others ([`Self::deliver_shared_observed`]).
    /// It has not yet given way to a transfer that had not failed.
    fn record_delivery_failure(&mut self, payment: u64) {
        self.delivery_failures += 1;
        let failed = FailedDelivery {
            failure: self.delivery_failures,
            yielded: false,
        };
        self.delivery_failed.insert(payment, failed);
    }

    /// Note that a shared delivery pass ordered as `order` attempted the
    /// transfer at position `at` of it, and the attempt has a result. An
    /// attempt on a transfer that had not failed makes every failed transfer
    /// of the pass owed the next lead; an attempt on the pass's lead takes
    /// that turn, from all of them. An attempt on another failed transfer
    /// changes nothing. The position tells the three apart, and the lead
    /// comes first, so only the lead's attempt and the first on a transfer
    /// that had not failed write anything. Called before the attempt's own
    /// failure, if any, is recorded, which leaves the attempted transfer not
    /// owed a lead.
    fn record_delivery_attempt(&mut self, order: &mut DeliveryOrder, at: usize) {
        let lead = usize::from(order.lead);
        let yielded = if at < lead {
            false
        } else if at < lead + order.fresh && !order.given_way {
            order.given_way = true;
            true
        } else {
            return;
        };
        for id in &order.failed {
            if let Some(failed) = self.delivery_failed.get_mut(id) {
                failed.yielded = yielded;
            }
        }
    }

    /// The order a shared delivery pass visits `ids` in
    /// ([`Self::deliver_shared_observed`]). Transfers that have not failed
    /// this session go in ID order, which keeps the payments of one sigil
    /// together; those that failed go after them, least recently failed
    /// first. If the pass holds both kinds, the least recently failed
    /// transfer that is due ([`Self::delivery_due`]) and has given way once
    /// ([`FailedDelivery::yielded`]) leads instead. Reads only: the state
    /// changes when an attempt has a result
    /// ([`Self::record_delivery_attempt`]).
    fn delivery_order(&self, ids: Vec<u64>) -> DeliveryOrder {
        let (mut fresh, mut failed): (Vec<_>, Vec<_>) = ids
            .into_iter()
            .partition(|id| !self.delivery_failed.contains_key(id));
        fresh.sort_unstable();
        failed.sort_unstable_by_key(|id| self.delivery_failed[id].failure);
        let owed = failed
            .iter()
            .position(|id| self.delivery_failed[id].yielded && self.delivery_due(*id))
            .filter(|_| !fresh.is_empty());
        let mut ids = Vec::with_capacity(fresh.len() + failed.len());
        let lead = owed.map(|at| failed[at]);
        ids.extend(lead);
        ids.extend(&fresh);
        ids.extend(failed.iter().filter(|&&id| Some(id) != lead));
        DeliveryOrder {
            ids,
            lead: lead.is_some(),
            fresh: fresh.len(),
            failed,
            given_way: false,
        }
    }

    /// Whether sent payment `payment`'s courier last refused its delivery
    /// this session because the recipient's mailbox was full (or rate
    /// limited this wallet after saying so). The payment stays
    /// `DeliveryFailed` and is delivered again like any other.
    pub fn mailbox_full(&self, payment: u64) -> bool {
        self.refused.get(&payment).is_some_and(|r| r.mailbox_full)
    }

    /// Whether the automatic delivery passes ([`Self::deliver_pending`],
    /// [`Self::deliver_completed`]) try payment `payment` now: false while
    /// they back off after its courier refused it for a full mailbox or a
    /// rate limit (see [`Self::mailbox_full`]).
    pub fn delivery_due(&self, payment: u64) -> bool {
        let due = self.refused.get(&payment).and_then(|r| r.due);
        due.is_none_or(|due| self.now().is_none_or(|now| now >= due))
    }

    fn seal_handoff(
        &self,
        transfer: &Transfer,
        handoff: CoinHandoff<P>,
    ) -> Result<DetachedHandoff, Error> {
        // A file carries no note either, and the payee of a noted coin
        // needs its note: such a coin goes only through a courier.
        if self.wallet.note(&transfer.coin).is_some() {
            return Err(Error::InvalidNote);
        }
        let opening = transfer
            .recipient_opening
            .ok_or(Error::NoOpening(transfer.id))?;
        // A file carries no card: the payee reads it without the courier.
        let sender = transfer
            .sender_card
            .filter(|_| !transfer.card_shared)
            .map(|index| self.wallet.mailbox_key(index));
        DetachedHandoff::seal(self.network.id(), &opening, sender.as_ref(), handoff)
            .ok_or(Error::BadHandoff)
    }

    /// Prepare a sealed download without marking it shared. The platform
    /// can prepare the bytes before the user's share gesture. Only a
    /// ratcheted payment has one: the file carries the completed proof, so
    /// the acknowledgement ([`Self::record_detached_share`]), which names
    /// the payment and not the file, can only be for a completed proof even
    /// when the wallet ratchets between the two calls.
    pub fn detached_handoff_for(&self, payment: u64) -> Result<DetachedHandoff, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        if transfer.confirmation != crate::Confirmation::Confirmed {
            return Err(WalletError::NotFinalised.into());
        }
        let proof = self.wallet.coin_proof(&transfer.coin_code())?;
        self.seal_handoff(&transfer, CoinHandoff::Coin(Box::new(proof)))
    }

    /// Record a post-ratchet share acknowledged by the platform: every file
    /// [`Self::detached_handoff_for`] prepares carries the completed proof.
    pub async fn record_detached_share(&mut self, payment: u64) -> Result<(), Error> {
        self.settle().await?;
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        if transfer.confirmation != crate::Confirmation::Confirmed {
            return Err(WalletError::NotFinalised.into());
        }
        if transfer.recipient_opening.is_none() {
            return Err(Error::NoOpening(payment));
        }
        self.record_delivery(payment, true).await
    }

    /// Prepare an existing transfer's proof without network I/O. A caller
    /// may release its wallet lock while uploading this immutable proof.
    pub fn delivery_proof(&self, payment: u64) -> Result<SentCoin<P>, Error> {
        self.delivery_proof_reusing(payment, None)
    }

    fn delivery_proof_reusing(
        &self,
        payment: u64,
        previous: Option<&Prepared<P>>,
    ) -> Result<SentCoin<P>, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        Ok(self
            .wallet
            .coin_proof_reusing(&transfer.coin_code(), previous)?)
    }

    /// Whether preparing sent payment `payment`'s proof after `previous`
    /// would run the prover, decided without proving.
    fn delivery_needs_prover(&self, payment: u64, previous: Option<&Prepared<P>>) -> bool {
        self.transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .is_some_and(|t| {
                self.wallet
                    .coin_proof_needs_prover(&t.coin_code(), previous)
            })
    }

    /// Whether this wallet would still hand out `prepared` as it is for
    /// payment `payment`: the payment is one it sent, its coin is finalised,
    /// and `prepared` proves the coin's finalisation under the current
    /// uniqueness window (the rule a delivery pass reuses a proof by).
    fn delivery_reuses(&self, payment: u64, prepared: &Prepared<P>) -> bool {
        self.transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .is_some_and(|t| self.wallet.coin_proof_reuses(&t.coin_code(), prepared))
    }

    /// The client that posts payment `payment`'s handoff: to its courier,
    /// through the route this service delivers to that courier by now
    /// ([`Self::set_local_delivery`]).
    fn delivery_courier(&self, payment: u64) -> Result<CourierClient, Error> {
        let transfer = self
            .transfer(payment)
            .ok_or(Error::NoSuchPayment(payment))?;
        self.delivery_client(transfer.courier.as_ref().ok_or(Error::NoCourier)?)
    }

    /// Persist the result of uploading a prepared proof. Transfer IDs are
    /// stable while other wallet operations run between preparation and upload.
    pub async fn record_delivery(&mut self, payment: u64, delivered: bool) -> Result<(), Error> {
        let mut rejected = Vec::new();
        self.record_deliveries(&[(payment, delivered)], &mut rejected)
            .await?;
        match rejected.pop() {
            Some((_, e)) => Err(e),
            None => Ok(()),
        }
    }

    /// Persist the results of uploading several prepared proofs, as
    /// [`Self::record_delivery`] does one, in a single revision: `results`
    /// pairs each payment with whether its courier took the upload. An entry
    /// that cannot be recorded (no such sent payment, or one not published)
    /// is added to `rejected` under its own id, even if saving the rest
    /// fails; the others are recorded and saved together, and the save's
    /// error, if any, is returned.
    pub async fn record_deliveries(
        &mut self,
        results: &[(u64, bool)],
        rejected: &mut Vec<(u64, Error)>,
    ) -> Result<(), Error> {
        self.settle().await?;
        let mut changes = Vec::with_capacity(results.len());
        for &(payment, delivered) in results {
            let Some(transfer) = self
                .transfer(payment)
                .filter(|t| t.direction == Direction::Sent)
            else {
                rejected.push((payment, Error::NoSuchPayment(payment)));
                continue;
            };
            if delivered {
                self.refused.remove(&payment);
            }
            if transfer.proof_delivered
                || (transfer.status == Status::Delivered
                    && transfer.confirmation != crate::Confirmation::Confirmed)
            {
                if delivered {
                    self.delivery_failed.remove(&payment);
                }
                continue;
            }
            // A refused mark leaves the transfer as it was.
            if self.mark_delivery(transfer.id, delivered) {
                changes.push((transfer, delivered));
            } else {
                rejected.push((transfer.id, WalletError::NotFinalised.into()));
            }
        }
        if changes.is_empty() {
            return Ok(());
        }
        // Roll back the tentative flags before the first await that can save them.
        self.wallet.count_revision();
        let snapshot = self.wallet.to_keyfile();
        for (transfer, _) in changes.iter().rev() {
            self.wallet.restore_delivery(transfer);
        }
        self.save_snapshot(&snapshot).await?;
        for (transfer, delivered) in changes {
            if delivered {
                // Only now is the delivery durable: until then a failed save
                // leaves it ranked as a failure for the next pass.
                self.delivery_failed.remove(&transfer.id);
            }
            self.mark_delivery(transfer.id, delivered);
            if delivered && !transfer.handoff_delivered {
                self.emit(Event::PaymentDelivered(
                    self.transfer(transfer.id).expect("existing payment"),
                ));
            }
        }
        Ok(())
    }

    fn mark_delivery(&mut self, id: u64, delivered: bool) -> bool {
        if delivered {
            self.wallet.mark_delivered(id)
        } else {
            self.wallet.mark_delivery_failed(id)
        }
    }

    /// Deliver a batch through short caller-supplied wallet locks. Uploads
    /// use this service's configured transport with no wallet guard held.
    /// The caller serializes passes over a batch and retains it for retries.
    pub async fn deliver_shared<L, F, G>(lock: L, batch: &mut DeliveryBatch<P>) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
    {
        Self::deliver_shared_while(lock, batch, || true).await
    }

    /// Like [`Self::deliver_shared`], but consult `may_upload` before each
    /// transfer and again after acquiring the wallet. Once an upload starts,
    /// its result is recorded even if the caller's deadline passes meanwhile.
    /// Unattempted transfers remain in the batch for the caller to discard or retry.
    pub async fn deliver_shared_while<L, F, G, C>(
        lock: L,
        batch: &mut DeliveryBatch<P>,
        may_upload: C,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
    {
        Self::deliver_shared_observed(lock, batch, may_upload, || {}).await
    }

    /// Deliver with a hook immediately before each courier HTTP upload.
    /// Preparation failures or a caller stopping after wallet-lock acquisition
    /// never invoke the hook, so callers can account for actual uploads only.
    /// Like the other automatic passes, a transfer whose courier refused it
    /// for a full mailbox or a rate limit is skipped until its delivery is
    /// due again ([`Self::delivery_due`]): neither uploaded nor reported, it
    /// stays in the batch for a later pass. One transfer is prepared and
    /// uploaded at a time, and a failed upload keeps its prepared handoff
    /// for the batch's retry. Only a saved delivery leaves its proof for a
    /// later transfer of the pass to reuse.
    ///
    /// A pass visits the transfers that have not failed this session in
    /// history order, then those whose last attempt failed, least recently
    /// failed first, except that a failed transfer that has given way once
    /// to one that had not failed leads, if due ([`Self::delivery_order`]).
    /// The state lives on the transfers and changes only when an attempt
    /// has a result. So with one upload per pass, attempts on a batch's
    /// transfers alternate between those that had not failed and its due
    /// failed ones, least recently failed first: after a transfer fails,
    /// the next attempt goes to another and the one after that to the
    /// least recently failed due one. Passes that attempt nothing, and
    /// other batches delivered in between, do not change this.
    pub async fn deliver_shared_observed<L, F, G, C, U>(
        lock: L,
        batch: &mut DeliveryBatch<P>,
        may_upload: C,
        on_upload: U,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
        U: FnMut(),
    {
        Self::deliver_groups(lock, batch, may_upload, on_upload, DeliveryMode::OneAtATime).await
    }

    /// Deliver normal faucet traffic in bounded groups of up to 16. The wallet
    /// is held during preparation and durable recording, and released for
    /// every upload. A group runs the prover at most once: transfers that
    /// reuse its proof (one finalisation) join it, and the first that needs
    /// another proof starts the next group. A transfer whose result cannot be
    /// recorded is reported alone and kept; the rest of its group is saved.
    /// A recovery request can yield the turn before any remaining upload, and
    /// `may_upload` is consulted again before each fresh proof. Handoffs the
    /// batch holds go first: a batch kept across passes
    /// ([`DeliveryBatch::carry_over`]) posts what the last pass prepared
    /// before preparing more, so it carries at most 16 handoffs over (a held
    /// one whose payment is not due is released to unprepared when skipped),
    /// and a group that holds one ends before the next fresh proof, so the
    /// held handoffs are uploaded before the prover runs again. Once a
    /// group is recorded, a handoff of it whose upload was attempted and
    /// that stays in the batch is released to unprepared, its payment kept
    /// for retry: the batch holds no payloads of failed uploads. After the
    /// held handoffs, transfers go in the order
    /// [`Self::deliver_shared_observed`] visits them in
    /// ([`Self::delivery_order`]), and a group's attempts update that order's
    /// state when the group is recorded.
    pub async fn deliver_grouped_while<L, F, G, C>(
        lock: L,
        batch: &mut DeliveryBatch<P>,
        may_upload: C,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
    {
        Self::deliver_groups(lock, batch, may_upload, || {}, DeliveryMode::Grouped).await
    }

    fn prepare_delivery(
        &self,
        id: u64,
        previous: Option<&Prepared<P>>,
    ) -> Result<PreparedDelivery<P>, Error> {
        let transfer = self.transfer(id).ok_or(Error::NoSuchPayment(id))?;
        Ok(PreparedDelivery {
            route: self.delivery_route(&transfer)?,
            proof: self.delivery_proof_reusing(id, previous)?,
            uploaded: false,
        })
    }

    fn delivery_route(&self, transfer: &Transfer) -> Result<DeliveryRoute, Error> {
        let courier = transfer.courier.as_ref().ok_or(Error::NoCourier)?;
        Ok(DeliveryRoute {
            client: self.delivery_client(courier)?,
            sender: transfer
                .sender_card
                .map(|index| self.wallet.mailbox_key(index)),
            card: self.attached_card(transfer)?,
            opening: transfer
                .recipient_opening
                .ok_or(Error::NoOpening(transfer.id))?,
            note: self.wallet.note(&transfer.coin).map(<[u8]>::to_vec),
        })
    }

    /// Snapshot a single ratcheted batch for a worker. Every route and witness
    /// comes from the wallet. Proving, encryption and HTTP can run off-lock.
    pub fn confirmed_delivery_job(
        &self,
        ids: &[u64],
    ) -> Result<impl FnOnce() -> Result<ConfirmedDeliveries<P>, Error> + use<P>, Error> {
        let instance = self.wallet.instance();
        let mut seen = HashSet::new();
        let mut routes = Vec::with_capacity(ids.len());
        let mut codes = Vec::with_capacity(ids.len());
        for &id in ids.iter().filter(|&&id| seen.insert(id)) {
            let transfer = self
                .transfer(id)
                .filter(|t| {
                    t.direction == Direction::Sent
                        && t.status == Status::Confirmed
                        && !t.proof_delivered
                })
                .ok_or(Error::NoSuchPayment(id))?;
            codes.push(transfer.coin_code());
            routes.push((id, self.delivery_route(&transfer)?));
        }
        let prove = self.wallet.finalised_batch_job(&codes)?;
        Ok(move || {
            let coins = prove()?;
            Ok(ConfirmedDeliveries {
                instance,
                sealed: None,
                deliveries: routes
                    .into_iter()
                    .zip(coins)
                    .map(|((id, route), proof)| {
                        let prepared = PreparedDelivery {
                            route,
                            proof,
                            uploaded: false,
                        };
                        (id, prepared)
                    })
                    .collect(),
                group: Vec::new(),
            })
        })
    }

    /// Persist one group's per-recipient outcomes
    /// ([`ConfirmedDeliveries::post_next`]) on the wallet that created the
    /// job, in one revision. Returns the entries that could not be recorded,
    /// each under its own id; the rest are saved without them. Like grouped
    /// delivery's own attempts, a post the courier did not take, an entry
    /// that could not be recorded, and every post of a group whose save
    /// failed are ranked as failed deliveries ([`Self::delivery_order`]), so
    /// ordinary passes try them after payments that have not failed; a saved
    /// acknowledgement clears the rank. Both a refusal's backoff
    /// ([`Self::delivery_due`]) and that rank are applied once per post: the
    /// same outcomes recorded again, after a failed save, extend no backoff
    /// and move no payment behind later failures.
    pub async fn record_courier_outcomes(
        &mut self,
        outcomes: &mut DeliveryOutcomes,
    ) -> Result<Vec<(u64, Error)>, Error> {
        if self.wallet.instance() != outcomes.instance {
            return Err(Error::ForeignDelivery);
        }
        if !outcomes.refusals_applied {
            outcomes.refusals_applied = true;
            for post in &outcomes.posts {
                if let Err(e) = &post.result {
                    self.record_refusal(post.id, e);
                }
            }
        }
        let statuses: Vec<_> = outcomes
            .posts
            .iter()
            .map(|post| (post.id, post.result.is_ok()))
            .collect();
        let mut rejected = Vec::new();
        let saved = self.record_deliveries(&statuses, &mut rejected).await;
        for post in &mut outcomes.posts {
            let failed = post.result.is_err()
                || saved.is_err()
                || rejected.iter().any(|(id, _)| *id == post.id);
            if failed && !post.ranked {
                post.ranked = true;
                self.record_delivery_failure(post.id);
            }
        }
        saved.map(|()| rejected)
    }

    async fn deliver_groups<L, F, G, C, U>(
        lock: L,
        batch: &mut DeliveryBatch<P>,
        may_upload: C,
        mut on_upload: U,
        mode: DeliveryMode,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
        U: FnMut(),
    {
        let width = mode.width();
        let mut failures = Vec::new();
        // History IDs put payments from one sigil together, so transfers
        // that have not failed go in ID order. Those that failed this session
        // go after them, but one owed a turn leads ([`Self::delivery_order`]):
        // when the caller's budget ends a pass early, a transfer that keeps
        // failing neither holds up the others nor is starved by new ones.
        // Each attempt's result updates that state
        // ([`Self::record_delivery_attempt`]). One at a time, the pass is
        // ordered before it starts, holding the wallet only to order more
        // than one transfer. Grouped, it is ordered in its first hold of the
        // wallet, and the handoffs the batch holds go first, so that a pass
        // posts them before it prepares others ([`DeliveryBatch::carry_over`]).
        // Each entry of `visit` keeps its position in the order, which the
        // attempt's result is recorded under.
        let mut ids: Vec<_> = batch.pending.keys().copied().collect();
        let total = ids.len();
        let mut order = match mode {
            DeliveryMode::OneAtATime if total > 1 => {
                Some(lock().await.delivery_order(std::mem::take(&mut ids)))
            }
            DeliveryMode::OneAtATime => Some(DeliveryOrder::unranked(std::mem::take(&mut ids))),
            DeliveryMode::Grouped => None,
        };
        let mut visit: Vec<(usize, u64)> = order
            .as_mut()
            .map(|order| {
                std::mem::take(&mut order.ids)
                    .into_iter()
                    .enumerate()
                    .collect()
            })
            .unwrap_or_default();
        let mut previous = None;
        let mut next = 0;
        let mut stopped = false;
        while next < total && !stopped {
            if !may_upload() {
                break;
            }
            // One at a time, only a delivery saved leaves its proof for the
            // next transfer to reuse, as without groups.
            let before = (mode == DeliveryMode::OneAtATime).then(|| previous.clone());
            let mut ready = Vec::new();
            {
                let mut wallet = lock().await;
                let order = order.get_or_insert_with(|| {
                    let mut order = wallet.delivery_order(std::mem::take(&mut ids));
                    visit = std::mem::take(&mut order.ids)
                        .into_iter()
                        .enumerate()
                        .collect();
                    // Stable: within each kind, the order stands.
                    visit.sort_by_key(|(_, id)| batch.pending[id].is_none());
                    order
                });
                let start = next;
                // At most one prover run per hold of the wallet, so claims and
                // recovery wait for one proof at most: a transfer that needs a
                // second fresh proof starts the next group.
                let mut proved = false;
                // Whether the group holds a handoff prepared before it: then
                // it proves nothing more, and uploads that handoff first.
                let mut holds = false;
                while next < total && next - start < width {
                    let (at, id) = visit[next];
                    if !wallet.delivery_due(id) {
                        // Grouped, a held handoff backing off gives up its
                        // payload, so the handoffs a pass prepares meanwhile
                        // keep what the batch holds within one group.
                        if mode == DeliveryMode::Grouped
                            && let Some(slot) = batch.pending.get_mut(&id)
                        {
                            *slot = None;
                        }
                        next += 1;
                        continue;
                    }
                    // Only this wallet's own preparations enter the cache: made
                    // in this pass, or kept in the batch from an earlier one.
                    // A kept one replaces the cache only where the cache would
                    // not serve its coin and it still would, so seeding never
                    // proves and never costs a reuse. The wallet checks the
                    // full finalisation and window before any reuse.
                    let slot = batch.pending.get_mut(&id).expect("pending");
                    if let Some(kept) = slot {
                        // A handoff never posted is posted only if the wallet
                        // would still hand out its proof; else it is prepared
                        // afresh below, like any other. One whose upload has
                        // started (kept only one at a time) is retried as it
                        // is. Either goes through
                        // the route the wallet delivers by now.
                        if !kept.uploaded && !wallet.delivery_reuses(id, &kept.proof.prepared) {
                            *slot = None;
                        } else {
                            match wallet.delivery_courier(id) {
                                Ok(client) => kept.route.client = client,
                                Err(e) => {
                                    wallet.record_delivery_attempt(order, at);
                                    wallet.record_delivery_failure(id);
                                    failures.push((id, e));
                                    next += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    match slot {
                        Some(kept) => {
                            holds = true;
                            if wallet.delivery_needs_prover(id, previous.as_ref())
                                && !wallet.delivery_needs_prover(id, Some(&kept.proof.prepared))
                            {
                                previous = Some(kept.proof.prepared.clone());
                            }
                        }
                        None => {
                            let fresh = wallet.delivery_needs_prover(id, previous.as_ref());
                            // Left for the next group, which starts with it.
                            if fresh && (proved || holds) {
                                break;
                            }
                            if fresh && !may_upload() {
                                stopped = true;
                                break;
                            }
                            proved |= fresh;
                            match wallet.prepare_delivery(id, previous.as_ref()) {
                                Ok(prepared) => {
                                    previous = Some(prepared.proof.prepared.clone());
                                    *slot = Some(Box::new(prepared));
                                }
                                Err(e) => {
                                    wallet.record_delivery_attempt(order, at);
                                    wallet.record_delivery_failure(id);
                                    failures.push((id, e));
                                    next += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    ready.push((at, id));
                    next += 1;
                }
            }
            let mut outcomes = Vec::new();
            for (at, id) in ready {
                if stopped || !may_upload() {
                    // Save any attempted uploads, then leave the rest for the next pass.
                    stopped = true;
                    break;
                }
                let prepared = batch
                    .pending
                    .get_mut(&id)
                    .and_then(Option::as_mut)
                    .expect("prepared");
                prepared.uploaded = true;
                on_upload();
                let result = prepared.post().await;
                outcomes.push((at, id, result));
            }
            if outcomes.is_empty() {
                continue;
            }
            let order = order.as_mut().expect("ordered in the group's first hold");
            let mut wallet = lock().await;
            let mut statuses = Vec::with_capacity(outcomes.len());
            for (at, id, result) in outcomes {
                wallet.record_delivery_attempt(order, at);
                statuses.push((id, result.is_ok()));
                if let Err(e) = result {
                    wallet.record_refusal(id, &e);
                    failures.push((id, e.into()));
                }
            }
            let mut rejected = Vec::new();
            let saved = match wallet.record_deliveries(&statuses, &mut rejected).await {
                Ok(()) => {
                    for &(id, delivered) in &statuses {
                        if delivered && !rejected.iter().any(|(r, _)| *r == id) {
                            batch.pending.remove(&id);
                        }
                    }
                    true
                }
                // Keep the entire group for retry and report the shared failure once.
                Err(e) => {
                    failures.push((statuses[0].0, e));
                    false
                }
            };
            // An upload the courier did not take, or whose acknowledgement
            // was not saved, stays in the batch, ranked as a failure.
            for &(id, delivered) in &statuses {
                if !delivered || !saved || rejected.iter().any(|(r, _)| *r == id) {
                    wallet.record_delivery_failure(id);
                    if let Some(before) = &before {
                        previous.clone_from(before);
                    }
                }
            }
            drop(wallet);
            failures.extend(rejected);
            // Grouped, an attempted handoff still in the batch (refused,
            // unrecorded, or its group unsaved) gives up its payload: the
            // payment is retried, prepared again, so a courier outage holds
            // no proof per failed payout. One at a time, it is retried as is.
            if mode == DeliveryMode::Grouped {
                for (id, _) in statuses {
                    if let Some(slot) = batch.pending.get_mut(&id) {
                        *slot = None;
                    }
                }
            }
        }
        failures
    }

    /// Pull every issued address's mailbox, in one batch listing per
    /// courier, open each entry under that address's mailbox key and act on it. An
    /// entry on the mailbox of a card kept for a contact, or of a request
    /// sent to one, is opened in authenticated mode under that contact's
    /// card keys, current first, and else in anonymous mode; on any other
    /// mailbox, the public card included, in anonymous mode only. Anonymous
    /// mode takes coin handoffs, and introductions on the public card;
    /// authenticated mode takes handoffs, requests, cancellations and
    /// contact updates, the last three only under the contact's current
    /// card key, since an earlier one may have leaked. A message of any
    /// other kind is refused. An entry that does not open is refused too,
    /// except on a mailbox kept for a contact, where it is left on the
    /// courier to expire and opened again by a later pull. A coin proof is credited at once, a
    /// pending coin once its sigil has landed ([`Self::complete_incoming`],
    /// run at the end) and kept meanwhile ([`Self::incoming`]). A request
    /// from a contact is recorded ([`Self::requests`]) and left in the
    /// mailbox until it is settled, when its entries are deleted; one
    /// settled already is deleted unlisted. An introduction is listed for the
    /// session ([`Self::introductions`]) and left in the mailbox until the
    /// user acts on it. A cancellation or contact update is applied and
    /// deleted. An entry that fails for a reason of its own is counted
    /// rejected, one whose anchor or time no proof service can chain yet is
    /// counted deferred and tried again. Every entry takes one path
    /// ([`Self::take_entry`]): what it produced is saved before the entry is
    /// skipped for the session or deleted from the courier; what the pull
    /// changes after that, a deletion's included, is saved at its end
    /// ([`Self::receive`]). A credit blocked by this wallet's own
    /// pending ratchet is deferred; other mail is still processed. A courier
    /// that cannot list or serve a mailbox ends the pull of its mailboxes
    /// only: the others are pulled, and the courier is named in
    /// [`Receipts::unreachable`]. A pull that a courier stops before its
    /// last mailbox for a rate limit (a `429` once this address has listed
    /// its budget of mailboxes, or fetched its budget of entries), or whose
    /// listing stops partway after some mailboxes were listed, has what it
    /// listed taken, and the courier is named in [`Receipts::partial`]
    /// instead: the next pull goes on with that courier from the mailbox,
    /// or the entry, it stopped at to the last mailbox, and with the other
    /// couriers left unfinished, not with those scanned to their end
    /// ([`Self::list_resume`]); if it moves none of them on, the pull after
    /// it pulls every courier ([`Receipts::pulled`] names those pulled).
    /// The first error is returned only by a full pull, when every courier
    /// is unreachable and the pull took nothing (credited or rejected
    /// nothing): receipts of what a pull took are never dropped, and an
    /// outage of an unfinished courier on a pull going on with it is named
    /// in [`Receipts::unreachable`] only.
    /// The wallet's own courier is not required, if some other courier is
    /// collected at. A failure of the wallet's own services or storage ends
    /// the pull.
    async fn pull(&mut self) -> Result<Receipts, Error> {
        let default = self.network.courier.clone();
        let groups = self.mailboxes(default.as_deref());
        // A position held for a courier no mailbox is collected at any more
        // would restrict the pulls for ever.
        self.list_resume
            .retain(|url, _| groups.iter().any(|(group, _)| group == url));
        // Going on with the couriers left unfinished, only those: one
        // scanned to its end would start again from its first mailbox and
        // spend the budget they may share on one node.
        let continuing = !std::mem::take(&mut self.pull_all_next) && !self.list_resume.is_empty();
        let pulled: Vec<&(String, Vec<(u32, Mailbox)>)> = groups
            .iter()
            .filter(|(url, _)| !continuing || self.list_resume.contains_key(url))
            .collect();
        let mut receipts = Receipts::default();
        // A courier that cannot be listed or fetched from does not stop the
        // others.
        let mut unreachable = None;
        for (url, group) in pulled.iter().copied() {
            self.pull_group(url, group, &mut receipts, &mut unreachable)
                .await?;
        }
        // A pull going on with unfinished couriers that moved none on (each
        // refused again before listing or fetching anything, or failed) is
        // followed by a full one.
        let advanced = pulled.iter().any(|(url, _)| {
            !receipts.unreachable.contains(url)
                && receipts
                    .partial
                    .iter()
                    .find(|p| &p.courier == url)
                    .is_none_or(|p| p.listed > 0 || p.fetched > 0)
        });
        self.pull_all_next = continuing && !advanced;
        // The acceptance variants this pull's introductions asked for again.
        self.send_answers().await;
        // The entries of requests settled since, a cancellation's included,
        // also when no mailbox is collected anywhere: a settled record's
        // arrival may name the only courier its entry is left at.
        self.forget_requests().await;
        if groups.is_empty() {
            return Err(Error::MissingConfig(
                "courier is required to pull coin proofs",
            ));
        }
        // Pending coins whose sigil has landed since, this pull's included.
        let completed = self.complete_incoming().await?;
        receipts.pending = self.wallet.incoming().len();
        receipts.received.extend(completed.received);
        receipts.rejected += completed.rejected;
        receipts.deferred += completed.deferred;
        receipts.pulled = pulled.iter().map(|(url, _)| url.clone()).collect();
        // Only a full pull fails for the couriers: one going on with
        // unfinished couriers names an outage of theirs in `unreachable`,
        // what the pulls before it took standing.
        match unreachable {
            Some(e)
                if !continuing
                    && receipts.unreachable.len() == pulled.len()
                    && receipts.received.is_empty()
                    && receipts.rejected == 0 =>
            {
                Err(e)
            }
            _ => Ok(receipts),
        }
    }

    /// Pull the mailboxes of `group` at the courier `url`. A failure to
    /// reach it ends only this group: the courier is named in the receipts, and
    /// the error kept in `unreachable` if it is the first. A pull the
    /// courier stops before the last mailbox is named in
    /// [`Receipts::partial`] instead, its next pull going on from the
    /// mailbox, or the entry, it stopped at ([`Self::list_resume`]): a
    /// listing that stops partway after some mailboxes were listed, whose
    /// entries are still taken; a listing refused for the rate limit before
    /// any mailbox was listed; and a fetch refused for the rate limit,
    /// which leaves that entry, those after it and the mailboxes after it to
    /// the next pull. Any other failure to list or fetch is a failure to
    /// reach the courier, after which the next pull is a full one.
    async fn pull_group(
        &mut self,
        url: &str,
        group: &[(u32, Mailbox)],
        receipts: &mut Receipts,
        unreachable: &mut Option<Error>,
    ) -> Result<(), Error> {
        let client = match self.courier_client(url) {
            Ok(client) => client,
            Err(e) => {
                receipts.unreachable.push(url.to_string());
                unreachable.get_or_insert(e);
                return Ok(());
            }
        };
        // From where the last pull stopped to the last mailbox; from the
        // start if that mailbox is no longer in the group.
        let (start, from) = self
            .list_resume
            .get(url)
            .and_then(|resume| {
                let start = group.iter().position(|(index, _)| *index == resume.index)?;
                Some((start, resume.at))
            })
            .unwrap_or((0, None));
        let mut group = group[start..].to_vec();
        let mailboxes: Vec<Mailbox> = group.iter().map(|(_, mailbox)| *mailbox).collect();
        let (lists, stopped) = client.list(&mailboxes).await;
        match group.get(lists.len()).filter(|_| stopped.is_some()) {
            // Listing stopped at its first mailbox: still within it, if
            // that is where the last pull stopped.
            Some((next, _)) => {
                let at = from.filter(|_| lists.is_empty());
                self.list_resume
                    .insert(url.to_string(), ListResume { index: *next, at });
            }
            None => {
                self.list_resume.remove(url);
            }
        }
        // Only the mailboxes listed are acted on, each with its own list.
        group.truncate(lists.len());
        let listed = lists.len();
        match stopped {
            Some(e) if listed == 0 && !e.is_rate_limited() => {
                // The next pull starts from the first mailbox again: a
                // mailbox that keeps failing to list must not keep the
                // pulls from the ones before it.
                self.list_resume.remove(url);
                receipts.unreachable.push(url.to_string());
                unreachable.get_or_insert(e.into());
                return Ok(());
            }
            Some(_) => receipts.partial.push(PartialPull {
                courier: url.to_string(),
                listed,
                fetched: 0,
            }),
            None => {}
        }
        let mut fetched = 0;
        // Each listing holds every entry the courier keeps in its mailbox:
        // an introduction an acceptance answers that is not among them is
        // gone, deleted or expired, and is not kept any more: a change of
        // its own, which the pull saves at its end though it takes nothing
        // else ([`Self::receive`]), so a reopened keyfile does not bring it
        // back.
        for ((index, _), entries) in group.iter().zip(&lists) {
            let held: Vec<Digest> = entries.iter().map(|entry| entry.id).collect();
            self.wallet.contacts_mut().keep_answered(url, *index, &held);
        }
        for (position, ((index, mailbox), entries)) in group.iter().zip(lists).enumerate() {
            // Within the mailbox this pull goes on at, the entries the scan
            // took or deferred before its fetch was refused are skipped,
            // tried again by the next scan from the first mailbox; from the
            // first entry if the refused one is gone. Only in that race,
            // another copy of the wallet deleting it meanwhile, may a pull
            // fetch again what the scan already fetched.
            let skip = from
                .filter(|_| position == 0)
                .and_then(|at| entries.iter().position(|entry| entry.id == at))
                .unwrap_or(0);
            for entry in entries.into_iter().skip(skip) {
                let seen = (url.to_string(), *index, entry.id);
                if self.seen.contains(&seen) {
                    continue;
                }
                let fetch = client.fetch(mailbox, &entry.id).await;
                if fetch.is_ok() {
                    fetched += 1;
                    if let Some(p) = receipts.partial.iter_mut().find(|p| p.courier == url) {
                        p.fetched = fetched;
                    }
                }
                let envelope = match fetch {
                    Ok(Some(envelope)) => envelope,
                    Ok(None) => continue,
                    // Refused for the rate limit: the next pull goes on at
                    // this entry, having worked through the mailboxes before
                    // it and the entries before it in this one; those it
                    // took are gone or skipped, and those it deferred are
                    // not fetched again until the next scan from the first
                    // mailbox. So a pull allowed at least one fetch gets
                    // further than the one before, deferred entries
                    // however many, and the scan reaches the last mailbox,
                    // unless the refused entry is deleted before the next
                    // pull, which then starts the mailbox over.
                    Err(e) if e.is_rate_limited() => {
                        self.list_resume.insert(
                            url.to_string(),
                            ListResume {
                                index: *index,
                                at: Some(entry.id),
                            },
                        );
                        receipts.partial.retain(|p| p.courier != url);
                        receipts.partial.push(PartialPull {
                            courier: url.to_string(),
                            listed: position,
                            fetched,
                        });
                        return Ok(());
                    }
                    // Named once: unreachable, if its listing stopped
                    // partway too. The next pull is a full one.
                    Err(e) => {
                        self.list_resume.remove(url);
                        receipts.partial.retain(|p| p.courier != url);
                        receipts.unreachable.push(url.to_string());
                        unreachable.get_or_insert(e.into());
                        return Ok(());
                    }
                };
                let outcome = match self.open_entry(*index, mailbox, &envelope) {
                    Some((sender, message)) => {
                        self.take_entry(*index, sender, message, url, mailbox, &entry)
                            .await
                    }
                    // On a mailbox kept for a contact, an entry that does not
                    // open may be a message under a card key not yet known,
                    // or one a leaked key sealed: it is left to expire, not
                    // deleted, and tried again by a later pull.
                    None if matches!(self.wallet.contacts().role(*index), Role::Contact(_)) => {
                        continue;
                    }
                    None => Err(Error::Courier(courier::ClientError::Malformed)),
                };
                match outcome {
                    Ok(Taken::Kept) => {
                        self.seen.insert(seen);
                    }
                    Ok(Taken::Again) => {}
                    Ok(Taken::Done(received)) => {
                        receipts.received.extend(received.map(|r| *r));
                        self.consume(seen).await;
                    }
                    Err(
                        Error::Pruned(_)
                        | Error::Unattested
                        | Error::Wallet(WalletError::PublicationPending | WalletError::IncomingFull),
                    ) => receipts.deferred += 1,
                    // Only failures intrinsic to the entry consume it. In
                    // particular, a failed node-supplied history proof must
                    // remain retryable even though it is a WalletError.
                    Err(
                        Error::PendingReceiptRejected
                        | Error::Courier(courier::ClientError::Malformed)
                        | Error::Wallet(
                            WalletError::BadCoinProof
                            | WalletError::CoinProofRejected
                            | WalletError::Balance(
                                BalanceError::WrongRecipient
                                | BalanceError::AlreadyReceived
                                | BalanceError::Overflow,
                            ),
                        )
                        | Error::Balance(
                            BalanceError::WrongRecipient
                            | BalanceError::AlreadyReceived
                            | BalanceError::Overflow,
                        ),
                    ) => {
                        self.consume(seen).await;
                        receipts.rejected += 1;
                    }
                    // Service, storage and proof-verification failures say
                    // nothing about this entry. Keep it for a later pull.
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Open a mailbox's message and, for a contact mailbox, verify its
    /// sender. Payments open in base mode and may carry separate attribution.
    /// Only the current contact key opens control messages, with one
    /// exception for re-acknowledging an exact applied rotation.
    fn open_entry(
        &self,
        index: u32,
        mailbox: &Mailbox,
        envelope: &[u8],
    ) -> Option<(Option<ContactId>, CourierMessage<P>)> {
        let hrp = self.network.chain.hrp();
        let contacts = self.wallet.contacts();
        let contact = match contacts.role(index) {
            Role::Contact(id) => contacts.get(id),
            _ => None,
        };
        if let Some(message) = open_message_for(hrp, &mailbox.opening, &mailbox.key, None, envelope)
        {
            return Some(match message {
                CourierMessage::AttributedHandoff {
                    handoff,
                    attribution,
                } => {
                    let sender = contact.filter(|contact| {
                        contact.cards().any(|card| {
                            verifies_attribution(
                                hrp,
                                mailbox.mailbox(),
                                &mailbox.key,
                                &card.opening.key,
                                &handoff,
                                &attribution,
                            )
                        })
                    });
                    (
                        sender.map(|contact| contact.id),
                        CourierMessage::Handoff { handoff },
                    )
                }
                // A card is kept only if its holder sent the handoff with it.
                CourierMessage::CardedHandoff {
                    handoff,
                    card,
                    attribution,
                } => {
                    let verified = verifies_carried_card(
                        hrp,
                        mailbox.mailbox(),
                        &mailbox.key,
                        &handoff,
                        &card,
                        &attribution,
                    );
                    let message = if verified {
                        CourierMessage::CardedHandoff {
                            handoff,
                            card,
                            attribution,
                        }
                    } else {
                        CourierMessage::Handoff { handoff }
                    };
                    (None, message)
                }
                message => (None, message),
            });
        }
        let contact = contact?;
        let open =
            |sender| open_message_for(hrp, &mailbox.opening, &mailbox.key, Some(sender), envelope);
        if let Some(message) = open(&contact.card.0.opening.key) {
            return Some((Some(contact.id), message));
        }
        let rotation = contact.applied_rotation.as_ref()?;
        let message = open(&rotation.previous)?;
        if let CourierMessage::ContactUpdate { card, time } = &message
            && rotation.matches(card, *time)
        {
            return Some((Some(contact.id), message));
        }
        None
    }

    /// Take entry `entry` of the mailbox at `index`, opened in the mode
    /// `sender` says: act on its message, then save what that produced,
    /// before the caller skips the entry for the session or deletes it from
    /// the courier. Every kind of message takes this one path, so no entry is
    /// passed over or deleted for a change a reopen would not have: a failed
    /// save is undone in memory, or kept there unsaved when storage cannot be
    /// read back ([`Self::persist_or_restore`]), and either way the entry is
    /// taken again by a later pull, which saves the change even when memory
    /// already has it. Acting on a message can save on its own (a coin
    /// credited, a rotation completed); a failed save after that is undone
    /// only back to the last save storage holds ([`Self::checkpoint`]), so
    /// memory never goes back past what storage holds and a later save
    /// cannot overwrite it with less. An entry to be deleted also waits for
    /// storage to be known to hold the wallet, which a keyfile just opened
    /// is not ([`Committed::durable`]).
    async fn take_entry(
        &mut self,
        index: u32,
        sender: Option<ContactId>,
        message: CourierMessage<P>,
        courier: &str,
        mailbox: &Mailbox,
        entry: &courier::Entry,
    ) -> Result<Taken, Error> {
        self.checkpoint = Some(self.wallet.clone());
        let taken = self
            .take_message(index, sender, message, courier, mailbox, entry)
            .await;
        let before = self.checkpoint.take().expect("set for the entry");
        let saved = match taken {
            Ok(taken) => self
                .save_unsaved(before, matches!(taken, Taken::Done(_)))
                .await
                .map(|()| taken),
            Err(e) => Err(e),
        };
        self.listed_before = None;
        saved
    }

    /// [`Self::persist_or_restore`] the wallet, which was `before`, unless it
    /// is the keyfile committed. That keyfile not known durable is left as
    /// storage reads it back, or, `durable`, saved as those same bytes
    /// ([`Self::ensure_saved`]).
    async fn save_unsaved(&mut self, before: Wallet<P>, durable: bool) -> Result<(), Error> {
        let keyfile = self.wallet.to_keyfile();
        match self.committed_as(&keyfile) {
            Some(false) if durable => self.save_bytes(&keyfile).await,
            Some(_) => Ok(()),
            None => self.persist_or_restore(before).await,
        }
    }

    /// Act on `message`, found as `entry` in the mailbox at `index`, opened
    /// in the mode `sender` says, in memory: [`Self::take_entry`] saves it.
    async fn take_message(
        &mut self,
        index: u32,
        sender: Option<ContactId>,
        message: CourierMessage<P>,
        courier: &str,
        mailbox: &Mailbox,
        entry: &courier::Entry,
    ) -> Result<Taken, Error> {
        // Authenticated under the sender's card, in a mailbox kept for it:
        // whatever the message, the sender holds this wallet's card for it,
        // so it read the acceptance, if one is owed. On the card a rotation
        // staged for it, it holds that card, which finishes the rotation as
        // an acknowledgement would, also when it learnt the card from an
        // acceptance answered again ([`Self::answer_introduction`]) rather
        // than from the rotation's update; an acknowledgement finishes it
        // only when it names that update.
        if let Some(from) = sender {
            self.wallet.contacts_mut().heard_from(from);
            if !matches!(message, CourierMessage::CardRotationAck { .. }) {
                self.finish_rotation(from, index, None, courier).await?;
            }
        }
        let role = self.wallet.contacts().role(index);
        let at = At {
            index,
            opening: mailbox.opening,
        };
        let arrival = Arrival {
            courier: courier.to_string(),
            index,
            entry: entry.id,
            posted_at: entry.posted_at,
        };
        match (sender, message) {
            // A noted handoff for a coin to another address than the
            // mailbox's own, at a mailbox that does not take note-derived
            // coins, is left on the courier for the session, neither taken
            // nor deleted. Its payer may hold a request this mailbox opted
            // in for that this wallet no longer knows of: one issued, or
            // opted in, after the backup this wallet was restored from was
            // written, and lost before the next upload. Deleting it would destroy
            // that payment; left, it is taken by a later session once the
            // address is opted in again ([`Self::accept_noted_at`]), or
            // expires there. Every such handoff is left alike, whether or
            // not its note opens its coin under this account's identity, so
            // what becomes of the entry does not tell that the mailbox is
            // this account's. A coin already credited is a copy, and goes
            // as any copy does.
            (_, CourierMessage::NotedHandoff { handoff, .. })
                if handoff.coin().recipient != at.opening.address()
                    && !self.wallet.accepts_noted_at(index)
                    && !self.wallet.has_received(&handoff.coin().id()) =>
            {
                Ok(Taken::Kept)
            }
            (_, CourierMessage::NotedHandoff { handoff, note }) => {
                let noted = self.note_payer(handoff.coin(), sender);
                let received = self
                    .take_handoff(handoff, at, entry.posted_at, Some(note))
                    .await;
                let received = self.unless_refused(noted, received)?;
                Ok(Taken::Done(received.map(Box::new)))
            }
            (_, CourierMessage::Handoff { handoff }) => {
                let noted = self.note_payer(handoff.coin(), sender);
                let received = self.take_handoff(handoff, at, entry.posted_at, None).await;
                let received = self.unless_refused(noted, received)?;
                Ok(Taken::Done(received.map(Box::new)))
            }
            (None, CourierMessage::CardedHandoff { handoff, card, .. }) => {
                let identifier = handoff.coin().seed;
                let mut received = self
                    .take_handoff(handoff, at, entry.posted_at, None)
                    .await?;
                // The coin is kept even if the card is not: it must be a
                // card ([`Self::card_refused`]: marked as one, for this
                // network, not one of this wallet's own) and name a courier,
                // or its payer could not be added from it.
                if self.card_refused(&card).is_none()
                    && card.courier.is_some()
                    && self
                        .wallet
                        .attach_payer_card(&identifier, Card(*card.clone()))
                    && let Some(received) = &mut received
                {
                    received.transfer.payer_card = Some(Card(*card));
                }
                Ok(Taken::Done(received.map(Box::new)))
            }
            (Some(from), CourierMessage::Request { request }) => {
                let hash = request.request_hash().map_err(Error::Request)?;
                // Nor one the user dismissed with an introduction from any
                // card this contact has had: the one it was accepted from,
                // which its origin keeps however many cards it has moved on
                // since, or one of those kept. The same signed request sent
                // again after the acceptance stays dismissed.
                let contact = self.contact(from)?;
                let dismissed = std::iter::once(contact.origin)
                    .chain(contact.cards().map(PaymentRequest::mailbox))
                    .any(|card| self.wallet.contacts().introduction_dismissed(card, &hash));
                if request
                    .check_scope(self.network.chain, self.network.id())
                    .is_err()
                    || self.wallet.contacts().is_tombstoned(&hash, from)
                    || dismissed
                {
                    return Ok(Taken::Done(None));
                }
                // Authenticated under the contact's current card.
                let card = contact.card.0.mailbox();
                self.wallet
                    .contacts_mut()
                    .take_request(&request, hash, from, card, arrival);
                Ok(Taken::Kept)
            }
            (Some(from), CourierMessage::Cancel { request_hash }) => {
                let at = self.now().unwrap_or(0);
                // Its entries are deleted at the end of the pull, once this
                // is saved.
                self.wallet.contacts_mut().cancelled(from, request_hash, at);
                Ok(Taken::Done(None))
            }
            (Some(from), CourierMessage::Decline { request_hash }) => {
                let at = self.now().unwrap_or(0);
                self.wallet.contacts_mut().settle_sent(
                    from,
                    &request_hash,
                    RequestState::Declined,
                    at,
                );
                Ok(Taken::Done(None))
            }
            (Some(from), CourierMessage::ContactUpdate { card, time }) => {
                if let Some(address) = self.apply_contact_update(from, card, time).await? {
                    if self.send_rotation_ack(from, address, time).await.is_ok() {
                        self.delete_entry(courier, index, &entry.id).await;
                    }
                    // The same envelope may be reposted if its acknowledgement
                    // was lost. Leave it out of the session's seen set.
                    return Ok(Taken::Again);
                }
                Ok(Taken::Done(None))
            }
            (Some(from), CourierMessage::CardRotationAck { mailbox, time }) => {
                self.finish_rotation(from, index, Some((mailbox, time)), courier)
                    .await?;
                Ok(Taken::Done(None))
            }
            // On the public card, and also on another of this wallet's
            // mailboxes, such as a retired public card, when a contact holds
            // the card or a request was taken under it: the request of an
            // accepted introduction stays in the mailbox it was posted to
            // until it is settled.
            (
                None,
                CourierMessage::Introduction {
                    card,
                    request,
                    attribution,
                },
            ) if role == Role::Public
                || self.wallet.contacts().holding(card.mailbox()).is_some()
                || request.as_deref().is_some_and(|r| {
                    r.request_hash().is_ok_and(|hash| {
                        self.wallet
                            .contacts()
                            .recorded_under(&hash, card.mailbox())
                            .is_some()
                    })
                })
                // A request this wallet paid, met on a card since retired,
                // is taken only to be recorded as paid before its entry is
                // deleted ([`Self::record_paid_entry`]).
                || request.as_deref().is_some_and(|r| self.paid_unrecorded(r)) =>
            {
                // Only the holder of the card's key can have sent it, with
                // exactly this request: anyone else's card is refused, and
                // so is one that is no card, or names no courier to answer.
                if self.card_refused(&card).is_some()
                    || card.courier.is_none()
                    || !verifies_introduction(
                        self.network.chain.hrp(),
                        mailbox.mailbox(),
                        &mailbox.key,
                        &card,
                        request.as_deref(),
                        &attribution,
                    )
                    || request.as_ref().is_some_and(|r| {
                        r.check_scope(self.network.chain, self.network.id())
                            .is_err()
                            || r.request_hash().is_err()
                    })
                {
                    return Err(Error::Courier(courier::ClientError::Malformed));
                }
                let request = request.map(|r| *r);
                let hash = request.as_ref().map(|r| r.request_hash().expect("checked"));
                let from_card = card.mailbox();
                let taken =
                    self.take_introduction_entry(role, card, request.clone(), hash, arrival, entry);
                // The one point every introduction entry passes before it is
                // deleted, by whatever branch: settled, dismissed, under a
                // card no longer accepted, or refused off the public card. A
                // request this wallet paid is recorded as paid first
                // ([`Self::record_paid_entry`]), saved before the entry is
                // deleted ([`Self::delete_entry`]), unless a contact's record
                // lists it, whose payment history names already.
                if matches!(
                    taken,
                    Ok(Taken::Done(_)) | Err(Error::Courier(courier::ClientError::Malformed))
                ) && let Some(request) = &request
                    && !self
                        .wallet
                        .contacts()
                        .received()
                        .iter()
                        .any(|r| Some(r.hash) == hash)
                {
                    self.record_paid_entry(from_card, request, entry.posted_at);
                }
                taken
            }
            _ => Err(Error::Courier(courier::ClientError::Malformed)),
        }
    }

    /// [`Self::take_message`] of an introduction whose card and request
    /// verified, met in a mailbox of role `role` as `entry`: kept under a
    /// contact's record or among [`Self::introductions`], or dealt with and
    /// to be deleted, which [`Self::take_message`] records first if this
    /// wallet paid the request.
    fn take_introduction_entry(
        &mut self,
        role: Role,
        card: PaymentRequest,
        request: Option<PaymentRequest>,
        hash: Option<Digest>,
        arrival: Arrival,
        entry: &courier::Entry,
    ) -> Result<Taken, Error> {
        // A request already taken under this card is that record's,
        // found again: the card's key authenticated the same sender,
        // whatever mailbox it is in now and whatever cards the contact
        // holds since. The same request under another card is not:
        // the card's key says who sent it.
        if let (Some(request), Some(hash)) = (&request, hash)
            && let Some(record) = self.wallet.contacts().recorded_under(&hash, card.mailbox())
        {
            let from = record.from;
            if self.wallet.contacts().is_tombstoned(&hash, from) {
                return Ok(Taken::Done(None));
            }
            self.wallet
                .contacts_mut()
                .take_request(request, hash, from, card.mailbox(), arrival);
            return Ok(Taken::Kept);
        }
        if let Some(contact) = self.wallet.contacts().holding(card.mailbox()) {
            // The card was accepted: its request, if it is the card
            // accepted and not since cancelled, paid or dismissed, is
            // the contact's, kept in the mailbox until dealt with.
            let from = contact.id;
            // A request not taken before is taken only on the public
            // card under the contact's current card, as a sender that
            // has not heard of the acceptance sends it. Off the public
            // card, such as on a retired one, or under a card the
            // contact has since replaced, whose key may have leaked,
            // it is refused.
            let current = contact.card.0.mailbox() == card.mailbox();
            if role != Role::Public || !current {
                return Err(Error::Courier(courier::ClientError::Malformed));
            }
            // And only under the card the introduction was accepted
            // from, the contact's first: under a later one it is
            // deleted unlisted.
            let accepted = contact
                .cards()
                .last()
                .is_some_and(|c| c.mailbox() == card.mailbox());
            // Not found before, under the card accepted: its sender
            // has not had the acceptance, which it is owed again.
            if accepted {
                self.answer_introduction(from, &card, &arrival)?;
            }
            // A request the user dismissed with an introduction from
            // this card is not listed again from it, accepted since
            // or not.
            let listed = accepted
                && hash.is_some_and(|h| {
                    !self.wallet.contacts().is_tombstoned(&h, from)
                        && !self
                            .wallet
                            .contacts()
                            .introduction_dismissed(card.mailbox(), &h)
                });
            let Some(request) = request.filter(|_| listed) else {
                return Ok(Taken::Done(None));
            };
            let hash = hash.expect("a request has its hash");
            self.wallet
                .contacts_mut()
                .take_request(&request, hash, from, card.mailbox(), arrival);
            return Ok(Taken::Kept);
        }
        // A request settled or dismissed from this card is deleted
        // unlisted.
        if hash.is_some_and(|h| {
            self.wallet.contacts().is_dismissed(&h)
                || self
                    .wallet
                    .contacts()
                    .introduction_dismissed(card.mailbox(), &h)
        }) {
            return Ok(Taken::Done(None));
        }
        let at = match self
            .introductions
            .iter()
            .position(|i| i.card.mailbox() == card.mailbox())
        {
            Some(at) => at,
            None => {
                if self.introductions.len() >= INTRODUCTIONS_KEPT {
                    self.listed_before = Some(self.introductions.clone());
                }
                self.introductions.push(Introduction {
                    card: card.clone(),
                    posted_at: entry.posted_at,
                    requests: Vec::new(),
                    bare: Vec::new(),
                    card_at: 0,
                });
                if self.introductions.len() > INTRODUCTIONS_KEPT {
                    // Listed no more this session: what it carried
                    // that this wallet paid is recorded first
                    // ([`Self::record_paid_from`]), and listed again if the
                    // save that holds the record fails and is undone
                    // ([`Self::listed_before`]).
                    let oldest = self.introductions.remove(0);
                    self.record_paid_from(oldest.card.mailbox(), &oldest.requests);
                }
                self.introductions.len() - 1
            }
        };
        self.introductions[at].take(card, request, arrival);
        Ok(Taken::Kept)
    }

    /// Done with the entry `seen` names (courier, mailbox index and entry),
    /// taken or refused: skip it for the rest of the session and delete it
    /// from the courier, once storage is known to hold the wallet
    /// ([`Self::delete_entry`]), since what made it deletable may be state a
    /// keyfile just opened holds but a failed save wrote. A deletion that
    /// fails, or waits for a save that fails, is not an error: the entry
    /// stays seen, and a later session takes it again, or refuses it as a
    /// copy of a coin already credited or kept.
    async fn consume(&mut self, seen: (String, u32, Digest)) {
        self.seen.insert(seen.clone());
        let (courier, index, entry) = seen;
        self.delete_entry(&courier, index, &entry).await;
    }

    /// Act on a coin handed to the mailbox of `mailbox`: credit a coin proof,
    /// keep a pending coin and credit it if its sigil has landed. A coin
    /// already received is dropped without work, as a copy. A coin proof a
    /// mailbox that takes note-derived coins refuses is refused all the
    /// same, and may be kept by the wallet for its note ([`Self::keep_refused`]).
    async fn take_handoff(
        &mut self,
        handoff: CoinHandoff<P>,
        at: At,
        posted_at: u64,
        note: Option<Vec<u8>>,
    ) -> Result<Option<Received>, Error> {
        if self.wallet.has_received(&handoff.coin().id()) {
            return Ok(None);
        }
        match handoff {
            CoinHandoff::Pending(pending) => {
                self.keep_pending(*pending, Some(posted_at), Some(at), note)
                    .await
            }
            // Boxed: the pull's future, which holds this one, stays small.
            CoinHandoff::Coin(proof) => Box::pin(self.take_proof(proof, at, note)).await,
        }
    }

    /// [`Self::take_handoff`] of a coin proof: credited through
    /// [`Self::receive_handoff`], and, refused at a mailbox that takes
    /// note-derived coins, refused all the same but perhaps kept by the
    /// wallet for its note ([`Self::keep_refused`]).
    async fn take_proof(
        &mut self,
        proof: Box<SentCoin<P>>,
        at: At,
        note: Option<Vec<u8>>,
    ) -> Result<Option<Received>, Error> {
        // A coin to the mailbox's own address is taken: no check here.
        let refused_here = proof.coin.recipient != at.opening.address()
            && self.wallet.accepts_noted_at(at.index)
            && self
                .check_payee(&proof.coin, Some(at), note.as_deref())
                .is_err();
        let kept = refused_here.then(|| proof.clone());
        let result =
            Box::pin(self.receive_handoff(Handoff::Proof(proof), Some(at), None, note)).await;
        let refused = matches!(
            result,
            Err(Error::Wallet(WalletError::Balance(
                BalanceError::WrongRecipient
            )))
        );
        if let Some(proof) = kept.filter(|_| refused) {
            // A proof to be kept that could not be saved leaves its entry
            // where it is, for a later pull: the storage error is the
            // entry's outcome.
            Box::pin(self.keep_refused(*proof)).await?;
        }
        result.map(Some)
    }

    /// Keep `proof`, a completed coin proof a mailbox that takes
    /// note-derived coins refused ([`Self::check_payee`]), for the note that
    /// may open it to come with a pending handoff of the same coin
    /// ([`Wallet::keep_proof`]). Kept only if it passes every check a credit
    /// makes but the opening: the coin is not credited here, nor kept
    /// already; the proof is of this network's window and not one that
    /// failed before ([`ProofsSeen`]); its anchor is a root the validator
    /// attests or one such a root extends, placed in this wallet's history
    /// ([`Self::attest_anchor`]); and it verifies. Every coin such a mailbox
    /// refuses goes through these same checks, whatever its recipient: one to
    /// another issued address of this wallet is never opened by a note and
    /// ages out of the set. Nothing here touches the courier: the entry is
    /// refused and deleted as any refused entry is, whatever this does. So a
    /// proof whose anchor cannot be placed now is not kept, rather than left
    /// on the courier to be tried again, which would make what becomes of
    /// the entry depend on the ledger services. Nor is the wallet moved onto
    /// the root the anchor's check reached. The set is saved without making
    /// the backup due ([`Self::persist_metadata_or_restore`]), so no upload
    /// follows from a refused entry: it reaches the backup with the next
    /// one. A proof not kept is no error; one to be kept whose save fails
    /// returns that error, so its entry is neither deleted nor counted
    /// refused, and a later pull keeps it: that depends only on the proof
    /// and on storage, never on whose address the coin pays.
    async fn keep_refused(&mut self, proof: SentCoin<P>) -> Result<(), Error> {
        if self.network.validator.is_none()
            || self.wallet.has_received(&proof.coin.id())
            || self
                .wallet
                .kept_proofs()
                .iter()
                .any(|kept| kept.coin.seed == proof.coin.seed)
            || proof.prepared.uniqueness_window != self.network.consensus.uniqueness_window
        {
            return Ok(());
        }
        let hash = hash(Untagged, &[&glass_core::wire::encode(&proof)]);
        if self.proofs_seen.failed(&hash) {
            return Ok(());
        }
        let unmoved = self.wallet.clone();
        let placed = self.attest_anchor(&proof, None).await;
        self.wallet = unmoved;
        if placed.is_err() {
            return Ok(());
        }
        if proof.check(self.wallet.prover()).is_err() {
            self.proofs_seen.verify_failed(hash);
            return Ok(());
        }
        let before = self.wallet.clone();
        if self.wallet.keep_proof(proof) {
            self.persist_metadata_or_restore(before).await?;
        }
        Ok(())
    }

    /// Credit `pending`'s coin, which came to `mailbox` with `note`, from a
    /// proof of it kept for its note ([`Self::keep_refused`]), if one is
    /// kept for that very candidate ([`Wallet::kept_proof_for`]), through
    /// the credit any proof takes ([`Self::receive_handoff`]), so its
    /// publication need not be found. `None` if none is kept or it did not
    /// credit: one refused for what it is (it does not verify, its coin is
    /// credited or does not open) is forgotten; one that could not be
    /// checked now (a service out or answering with evidence that does not
    /// verify, the anchor not placeable, a save that failed) is kept for the
    /// next pass.
    async fn credit_kept(
        &mut self,
        pending: &PendingCoin<P>,
        mailbox: Option<At>,
        note: Option<Vec<u8>>,
    ) -> Option<Received> {
        let proof = self.wallet.kept_proof_for(pending)?;
        let seed = proof.coin.seed;
        match self
            .receive_handoff(Handoff::Proof(Box::new(proof)), mailbox, None, note)
            .await
        {
            Ok(received) => Some(received),
            // Only what is wrong with the proof or its coin: the proof does
            // not verify, is of another window or failed before
            // (`CoinProofRejected`), the coin is credited already, its
            // recipient does not open, or it would overflow the balance.
            // What a service answered (`InvalidProof`, an unchainable root,
            // a relation refusing evidence it supplied) or a service being
            // out keeps the proof, which was verified when it was kept.
            Err(
                Error::Wallet(
                    WalletError::BadCoinProof
                    | WalletError::CoinProofRejected
                    | WalletError::Balance(
                        BalanceError::WrongRecipient
                        | BalanceError::AlreadyReceived
                        | BalanceError::Overflow,
                    ),
                )
                | Error::Balance(
                    BalanceError::WrongRecipient
                    | BalanceError::AlreadyReceived
                    | BalanceError::Overflow,
                ),
            ) => {
                if self.wallet.drop_kept_proof(&seed) {
                    let _ = self.persist_metadata().await;
                }
                None
            }
            Err(_) => None,
        }
    }

    /// Keep a pending coin handed to this wallet, once checked, cheapest
    /// check first: the receipt verifies under the key this network's
    /// admitting party signs with ([`Network::pinned_publisher`]) over the
    /// sigil, the coin pays an address this wallet issued (the one of
    /// `mailbox`, if it came through a mailbox) and is new, and it opens in
    /// the pending tree its prepare proof states. The prepare proof, and
    /// that it names the sigil ([`PendingCoin::verify`]), are checked once
    /// for the exact prepared statement ([`ProofsSeen`]). The sigil's anchor
    /// is attested before the wallet takes the coin
    /// ([`Wallet::receive_pending`]): by the validator, or by its signature
    /// relayed with a service's opening of the anchor. A landed handoff
    /// whose anchor is neither attested nor opened is completed from its
    /// publication. If the queue is full, an
    /// already-landed handoff is completed directly without a slot.
    /// Unlanded overflow and unknown anchors remain retryable.
    async fn keep_pending(
        &mut self,
        pending: PendingCoin<P>,
        posted_at: Option<u64>,
        mailbox: Option<At>,
        note: Option<Vec<u8>>,
    ) -> Result<Option<Received>, Error> {
        let key = self.network.pinned_publisher().ok_or(Error::MissingConfig(
            "the network's publisher key, which signs receipts, is required to take a pending \
             coin: publisher_key under L1 sequencing, validator under validator sequencing",
        ))?;
        if !sigil_anchor(&pending.coin.prepared.statement)
            .is_some_and(|anchor| key.verify(&pending.sigil, anchor, &pending.receipt))
        {
            return Err(Error::PendingReceiptRejected);
        }
        let noted = self.check_payee(&pending.coin.coin, mailbox, note.as_deref())?;
        // The note that opens a note-derived coin is its own, whatever note
        // this handoff came with.
        let (note, noted_at) = match noted {
            Some((index, opening)) => (Some(opening), Some(index)),
            None => (note, None),
        };
        if self.wallet.has_received(&pending.coin.coin.id()) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived).into());
        }
        let cached = self.check_prepared(&pending)?;
        // A receipt promises inclusion, but authenticates no anchor. Do not
        // persist roots that the proof services can never locate.
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "proof services are required to authenticate a pending coin's anchor",
        ))?;
        // The sigil's anchor binds its block count, so attesting it is all
        // a pending coin's endpoint needs: by the validator, or, if it is out
        // or does not have the root, by a service's opening of the root with
        // the validator's signature relayed beside it.
        let end = sigil_anchor(&pending.coin.prepared.statement)
            .map(StateRoot::of)
            .ok_or(Error::PendingReceiptRejected)?;
        let attested = match proofs.attest(&end).await {
            Ok(_) => Ok(()),
            Err(e) if proofs::inconclusive(&e) => proofs.exclusion_ordinal(&end).await.map(|_| ()),
            Err(e) => Err(e),
        };
        match attested {
            Ok(()) => {}
            // The opening of an older root is history a pruned vRPC no
            // longer rebuilds, and the validator may be out. A sigil that
            // has landed needs neither: completing its coin binds the anchor
            // to the publication by the verified extension from it, under
            // the publication root's own attestation, and the coin is
            // credited as handed over whole, with nothing kept pending or
            // cached. One not landed still needs the anchor attested.
            Err(unattested) if proofs::inconclusive(&unattested) => {
                return match self.credit_landed(&proofs, pending, mailbox, note).await {
                    Ok(Some(received)) => Ok(Some(received)),
                    Ok(None) => Err(unattested),
                    Err(e) if proofs::inconclusive(&e) => Err(unattested),
                    Err(e) => Err(e),
                };
            }
            Err(e) => return Err(e),
        }
        if !cached {
            self.proofs_seen
                .verify_succeeded(&pending.sigil, &pending.coin.prepared);
        }
        let before = self.wallet.clone();
        match self.wallet.receive_pending_with_note(
            pending.clone(),
            posted_at,
            note.clone(),
            noted_at,
        ) {
            Ok(kept) => {
                if kept && let Err(e) = self.receipt_noted(&pending.coin.coin.seed) {
                    self.wallet = before;
                    return Err(e);
                }
                // An earlier save may have failed after changing in-memory
                // state. Confirm durability even when the coin was already kept.
                self.persist_or_restore(before).await?;
                Ok(None)
            }
            Err(WalletError::IncomingFull) => {
                // The queue bounds retained preconfirmations, not settled
                // payments. A landed handoff needs no incoming slot.
                self.credit_landed(&proofs, pending, mailbox, note)
                    .await?
                    .ok_or(WalletError::IncomingFull.into())
                    .map(Some)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Credit a pending coin whose sigil has landed, without keeping it:
    /// its proof is completed from the publication
    /// ([`Self::complete_pending_proof`]) and credited as a proof handed
    /// over whole, at the mailbox it came to, if any. `None` if no service
    /// has the publication.
    async fn credit_landed(
        &mut self,
        proofs: &Proofs,
        pending: PendingCoin<P>,
        mailbox: Option<At>,
        note: Option<Vec<u8>>,
    ) -> Result<Option<Received>, Error> {
        if let Some(received) = Box::pin(self.credit_kept(&pending, mailbox, note.clone())).await {
            return Ok(Some(received));
        }
        let PrepareStatement::Sigil {
            entry,
            sigil_anchor,
            excluded,
            ..
        } = pending.coin.prepared.statement
        else {
            return Err(WalletError::CoinProofRejected.into());
        };
        let Some(located) = proofs
            .locate(&pending.nullifier(), &entry, &sigil_anchor)
            .await?
            .settled()?
        else {
            return Ok(None);
        };
        let (prefix, _) = proofs
            .consistency(&StateRoot::of(&excluded.anchor), &located.attested.root())
            .await?;
        let proof =
            Self::complete_pending_proof(pending, located.landing(prefix), self.wallet.prover())?;
        // The landing's root was attested when it was found: crediting
        // asks no service to attest it again.
        self.receive_handoff(
            Handoff::Proof(Box::new(proof)),
            mailbox,
            Some(located.attested),
            note,
        )
        .await
        .map(Some)
    }

    /// Whether `coin`, which came with `note`, is for this wallet. One that
    /// arrived in a mailbox must pay that mailbox's own address: `mailbox`
    /// is the opening of a mailbox the wallet issued and collects, so the
    /// address it opens to is one of the wallet's, and a coin for any other
    /// is refused without scanning the issued addresses. One handed over
    /// with no mailbox must pay an address the wallet issued.
    ///
    /// A mailbox that takes note-derived coins
    /// ([`Wallet::accept_noted_at`]) also takes a coin to the address its
    /// note derives under this account's identity ([`Address::of_note`]),
    /// and nothing else (a coin to another issued address of this wallet is
    /// refused there, whatever note comes with it, as at any other mailbox
    /// but its own): the note that opens it is the one it came with,
    /// or that of a pending handoff of it this mailbox took
    /// ([`Wallet::saved_noted`]). Any other coin there is refused alike
    /// ([`BalanceError::WrongRecipient`], and its entry deleted), whether its
    /// recipient is another issued address, an address unknown here, or one
    /// its note does not open: nothing a courier sees tells those apart. A
    /// bare proof of a note-derived coin with no such candidate is refused
    /// too; the wallet may keep the proof itself, whatever its recipient, for
    /// a pending handoff that brings its note ([`Self::keep_refused`]).
    /// No other mailbox takes one, so a coin posted
    /// to a mailbox does not tell, by being taken, that the mailbox is of
    /// the account a published identity names; a pull leaves a noted
    /// handoff for another address there on the courier rather than refuse
    /// it, since the opt-in may be one this wallet lost
    /// ([`Self::take_message`]). A coin handed over with no
    /// mailbox is taken as note-derived only from the note of a pending
    /// handoff of it already taken, whose acceptance it inherits.
    ///
    /// `Some` for a note-derived coin: the issued index of the mailbox that
    /// takes it and the note that opens it.
    fn check_payee(
        &self,
        coin: &glass_core::claim::coin::Coin,
        mailbox: Option<At>,
        note: Option<&[u8]>,
    ) -> Result<Option<(u32, Vec<u8>)>, Error> {
        let refused = || Err(WalletError::Balance(BalanceError::WrongRecipient).into());
        let recipient = coin.recipient;
        match mailbox {
            Some(at) if at.opening.address() == recipient => Ok(None),
            Some(At { index, .. }) => {
                // A coin to an issued address is taken at that address's
                // own mailbox only, never as note-derived at another.
                if !self.wallet.accepts_noted_at(index)
                    || self.wallet.index_of_address(recipient).is_some()
                {
                    return refused();
                }
                if let Some(note) = note
                    && self
                        .wallet
                        .opening_blind(recipient, Some((index, note)))
                        .is_some()
                {
                    return Ok(Some((index, note.to_vec())));
                }
                match self.wallet.saved_noted(&coin.seed, recipient, Some(index)) {
                    Some(saved) => Ok(Some(saved)),
                    None => refused(),
                }
            }
            None if self.wallet.index_of_address(recipient).is_some() => Ok(None),
            None => match self.wallet.saved_noted(&coin.seed, recipient, None) {
                Some(saved) => Ok(Some(saved)),
                None => refused(),
            },
        }
    }

    /// Check the coin's opening and its prepared proof. Return whether the
    /// exact prepared statement was already verified with an authenticated
    /// ordinal. A fresh statement is cached only after that ordinal check.
    fn check_prepared(&mut self, pending: &PendingCoin<P>) -> Result<bool, Error> {
        let prepared = &pending.coin.prepared;
        let uniqueness_window = self.network.consensus.uniqueness_window;
        if prepared.uniqueness_window != uniqueness_window {
            return Err(WalletError::CoinProofRejected.into());
        }
        let opens = prepared
            .statement
            .pending()
            .opens(&pending.coin.coin.outgoing_leaf(), &pending.coin.opening);
        // A sigil may come with a newer prepare proof than the one verified
        // for it, over a newer excluded point (`docs/shielded-csv-sigil-mac.md`
        // §7): that one is verified afresh.
        if self.proofs_seen.verified(&pending.sigil) == Some(prepared) {
            if !opens {
                return Err(WalletError::CoinProofRejected.into());
            }
            return Ok(true);
        }
        let proof = hash(Untagged, &[&glass_core::wire::encode(prepared)]);
        if self.proofs_seen.failed(&proof) || !opens {
            return Err(WalletError::CoinProofRejected.into());
        }
        if !self.wallet.prover().verify_prepared(prepared) {
            self.proofs_seen.verify_failed(proof);
            return Err(WalletError::CoinProofRejected.into());
        }
        // A proof that verifies but names another sigil is no failure of the
        // proof: the sigil and its receipt can be attached to any.
        if !pending.names_its_sigil() {
            return Err(WalletError::CoinProofRejected.into());
        }
        Ok(false)
    }

    /// Both queued completion and overflow use the same publication/history
    /// checks. Invalid node evidence remains retryable, unlike a bad handoff.
    fn complete_pending_proof(
        pending: PendingCoin<P>,
        landing: Landing,
        prover: &P,
    ) -> Result<SentCoin<P>, Error> {
        // `PendingCoin::complete` matches the prepare statement to the
        // signed sigil, and checks the landing by `next`.
        pending
            .complete(landing, prover)
            .map_err(|_| WalletError::CoinProofRejected.into())
    }

    /// Credit every pending incoming coin whose sigil has landed
    /// ([`Self::incoming`]): for each sigil, the publication proof from the
    /// vRPC or archive under a root the validator attests, the consistency
    /// proof from the sigil's anchor to it, and then each coin's
    /// proof completed ([`PendingCoin::complete`]) and credited as a proof
    /// handed over whole would be. A coin whose sigil landed behind other
    /// entries fails ([`Wallet::fail_incoming_coin`]), counted rejected:
    /// the sender hands it over again with a newer prepare proof. A sigil not
    /// landed yet is left pending until its expiry evidence, verified under
    /// an attested root (`docs/shielded-csv-sigil-mac.md` §10 item 12),
    /// allows its coins to be dropped and counted rejected; unavailable or
    /// invalid node evidence leaves them retryable. The payer re-signs and
    /// hands expired coins over again. Nothing happens without the
    /// proof services, or while this wallet's own finalisation is pending.
    pub async fn complete_incoming(&mut self) -> Result<Receipts, Error> {
        self.settle().await?;
        let result = self.complete_pending().await;
        self.settle_paid_requests().await?;
        result
    }

    async fn complete_pending(&mut self) -> Result<Receipts, Error> {
        let mut receipts = Receipts::default();
        let Some(proofs) = self.proofs()? else {
            receipts.pending = self.wallet.incoming().len();
            return Ok(receipts);
        };
        if self.wallet.ratchet_pending() || self.wallet.incoming().is_empty() {
            receipts.pending = self.wallet.incoming().len();
            return Ok(receipts);
        }
        // A candidate whose proof was kept for its note is credited from
        // that proof, its publication not sought.
        let kept: Vec<_> = self
            .wallet
            .incoming()
            .iter()
            .filter(|i| self.wallet.kept_proof_for(&i.pending).is_some())
            .map(|i| (i.pending.clone(), i.note.clone()))
            .collect();
        for (pending, note) in kept {
            if self.wallet.has_received(&pending.coin.coin.id()) {
                continue;
            }
            if let Some(received) = Box::pin(self.credit_kept(&pending, None, note)).await {
                receipts.received.push(received);
            }
        }
        if self.wallet.incoming().is_empty() {
            receipts.pending = 0;
            return Ok(receipts);
        }
        let mut sigils = Vec::new();
        for incoming in self.wallet.incoming() {
            if !sigils.contains(&incoming.pending.sigil) {
                sigils.push(incoming.pending.sigil);
            }
        }
        for sigil in sigils {
            let nullifier = sigil.nullifier();
            // Every candidate of one sigil states its entry and sigil
            // anchor; they differ at most in the excluded point.
            let Some((entry, sigil_anchor)) = self
                .wallet
                .incoming()
                .iter()
                .find(|i| i.pending.sigil == sigil)
                .and_then(|i| match i.pending.coin.prepared.statement {
                    PrepareStatement::Sigil {
                        entry,
                        sigil_anchor,
                        ..
                    } => Some((entry, sigil_anchor)),
                    PrepareStatement::Finalised(_) => None,
                })
            else {
                continue;
            };
            let end = StateRoot::of(&sigil_anchor);
            let located = match proofs.locate(&nullifier, &entry, &sigil_anchor).await {
                Ok(Sought::Found(located)) => located,
                Ok(Sought::None) => {
                    match proofs
                        .candidate_expiry(&nullifier, &entry, end, self.network.consensus)
                        .await?
                    {
                        CandidateExpiry::Expired(_) => {
                            self.drop_dead(&sigil, &mut receipts).await?
                        }
                        CandidateExpiry::Unavailable => receipts.deferred += 1,
                    }
                    continue;
                }
                // A wrong answer and no evidence is the node's fault to
                // report, and the coins wait.
                Ok(Sought::Unknown(wrong)) if !proofs::inconclusive(&wrong) => {
                    return Err(wrong);
                }
                Ok(Sought::Unknown(_)) => {
                    // No usable occurrence is not the end of it: one the
                    // vRPC saw ahead of the validator may be a later
                    // recurrence, and the expiry evidence may be verified
                    // and attested all the same, also while the
                    // inclusion lookups are out. Only verified expiry
                    // evidence drops the coins; anything else waits.
                    let expiry = proofs
                        .candidate_expiry(&nullifier, &entry, end, self.network.consensus)
                        .await;
                    if matches!(expiry, Ok(CandidateExpiry::Expired(_))) {
                        self.drop_dead(&sigil, &mut receipts).await?;
                    } else {
                        receipts.deferred += 1;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            let coins: Vec<_> = self
                .wallet
                .incoming()
                .iter()
                .filter(|i| i.pending.sigil == sigil)
                .map(|i| (i.pending.clone(), i.note.clone()))
                .collect();
            for (pending, note) in coins {
                // The landing's prefix runs from the excluded anchor this
                // candidate's prepare proof states.
                let excluded = match pending.coin.prepared.statement {
                    PrepareStatement::Sigil { excluded, .. } => excluded.anchor,
                    PrepareStatement::Finalised(_) => continue,
                };
                let prefix = match proofs
                    .consistency(&StateRoot::of(&excluded), &located.attested.root())
                    .await
                {
                    Ok((prefix, _)) => prefix,
                    Err(e) if proofs::inconclusive(&e) => {
                        receipts.deferred += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let landing = located.landing(prefix);
                let proof = match Self::complete_pending_proof(
                    pending.clone(),
                    landing.clone(),
                    self.wallet.prover(),
                ) {
                    Ok(proof) => proof,
                    // Other entries ahead of it after the excluded point:
                    // the payment fails, its proof and sigil dropped, so a
                    // sender cannot keep them here by spamming first. The
                    // sender hands the coin over again with a newer prepare
                    // proof for the same sigil
                    // (`docs/shielded-csv-sigil-mac.md` §7).
                    Err(Error::Wallet(WalletError::CoinProofRejected))
                        if next(
                            &pending.coin.prepared.statement,
                            &landing,
                            self.wallet.prover().uniqueness_window(),
                        )
                        .is_err() =>
                    {
                        if self.wallet.fail_incoming_coin(&pending) {
                            self.persist().await?;
                            receipts.rejected += 1;
                        } else {
                            receipts.deferred += 1;
                        }
                        continue;
                    }
                    Err(Error::Wallet(WalletError::CoinProofRejected)) => {
                        if self.wallet.drop_incoming_coin(&pending) {
                            self.persist().await?;
                            receipts.rejected += 1;
                        } else {
                            receipts.deferred += 1;
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                match self
                    .receive_handoff(
                        Handoff::Proof(Box::new(proof)),
                        None,
                        Some(located.attested),
                        note,
                    )
                    .await
                {
                    Ok(received) => receipts.received.push(received),
                    Err(Error::Pruned(_) | Error::Unattested) => receipts.deferred += 1,
                    Err(
                        Error::Wallet(
                            WalletError::BadCoinProof
                            | WalletError::CoinProofRejected
                            | WalletError::Balance(
                                BalanceError::WrongRecipient
                                | BalanceError::AlreadyReceived
                                | BalanceError::Overflow,
                            ),
                        )
                        | Error::Balance(
                            BalanceError::WrongRecipient
                            | BalanceError::AlreadyReceived
                            | BalanceError::Overflow,
                        ),
                    ) => {
                        if self.wallet.drop_incoming_coin(&pending) {
                            self.persist().await?;
                            receipts.rejected += 1;
                        } else {
                            receipts.deferred += 1;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        receipts.pending = self.wallet.incoming().len();
        Ok(receipts)
    }

    /// Drop the candidates of `sigil`, which can no longer land, counting
    /// them rejected, and save. One whose coin has a kept proof is held
    /// ([`Wallet::drop_incoming`]) and counted deferred: the proof may still
    /// credit the coin, and only the candidate holds the note that opens it.
    async fn drop_dead(&mut self, sigil: &Sigil, receipts: &mut Receipts) -> Result<(), Error> {
        let before = self
            .wallet
            .incoming()
            .iter()
            .filter(|i| &i.pending.sigil == sigil)
            .count();
        let dropped = self.wallet.drop_incoming(sigil).len();
        receipts.rejected += dropped;
        if dropped < before {
            receipts.deferred += 1;
        }
        if dropped > 0 {
            self.persist().await?;
        }
        Ok(())
    }

    /// Whether this wallet is an older copy of its account ([`Error::StaleWallet`],
    /// told without signing anything): the ledger holds a sigil under its next
    /// key, which only a newer state of the account (a copy that went on, or the
    /// state a backup was made before) could have published. Every proof
    /// service is asked for a publication under the key first, so one that
    /// lags behind another, its tip before the publication, proves nothing
    /// over it. Told current only then, and only on proof: a range
    /// non-inclusion proof, as a payment is signed on, that the key is
    /// unspent from the wallet's anchor through a root the validator attests
    /// and no older than the newest tip any proof service names (tiled from
    /// the vRPC, or the archive past its retention). A service that lags,
    /// serves nothing, or not that far back proves nothing, and one whose
    /// tip cannot be read leaves the newest tip unknown. Neither is an
    /// error, which the caller holds on. A wallet with a sigil of its own
    /// pending is not told stale here, as that sigil may be the one under
    /// the key; one that conflicts with it is told when it is published or
    /// ratcheted on ([`Error::SpentByAnotherCopy`]).
    pub async fn behind_its_account(&self) -> Result<bool, Error> {
        if self.wallet.ratchet_pending() {
            return Ok(false);
        }
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to tell whether a wallet is an \
             older copy of its account",
        ))?;
        if Self::account_key_published(&proofs, self.wallet.next_nullifier(), self.wallet.anchor())
            .await?
        {
            return Ok(true);
        }
        let window = self.network.consensus.uniqueness_window;
        let (range, extension) = proofs
            .range_to_freshest(
                &self.wallet.next_nullifier(),
                &self.wallet.anchor(),
                &self.wallet.ledger_state(),
                window,
            )
            .await?;
        self.wallet
            .verify_lifetime_uniqueness(&range, &extension.tip, window)?;
        Ok(false)
    }

    /// A publication blocks this account only within the lifetime of its key.
    async fn account_key_published(
        proofs: &Proofs,
        nullifier: Nullifier,
        anchor: StateRoot,
    ) -> Result<bool, Error> {
        Ok(proofs
            .publication(&nullifier, InclusionStart::At(anchor), None)
            .await?
            .settled()?
            .is_some())
    }

    /// The DA transaction carrying the sender's block, when unambiguous.
    async fn locate_sender_publication(&self, anchor: &StateRoot) -> Option<String> {
        let proofs = self.proofs().ok()??;
        proofs.block_link(anchor).await
    }

    /// The coin of a sent payment, from the finalisation that took it in
    /// ([`Wallet::coin_proof`]): a prepare proof of that finalisation and the
    /// coin's opening in its pending tree. The finalisation's ledger is the
    /// coin's time, so the coin is built from the keyfile alone once the
    /// payment's publication has been ratcheted on; a coin still pending
    /// sits at or beyond the finalised count and cannot be handed over so,
    /// though it can be handed over pending ([`Self::deliver`]).
    pub async fn coin_proof(&self, code: CoinCode) -> Result<Proven<P>, Error> {
        Ok(Proven {
            proof: self.wallet.coin_proof(&code)?,
        })
    }

    /// [`Self::coin_proof`] for a payment in the history, by its id.
    pub async fn coin_proof_for(&self, payment: u64) -> Result<Proven<P>, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        self.coin_proof(transfer.coin_code()).await
    }

    /// What [`Self::deliver`] would hand over for payment `payment`, without
    /// delivering it: the coin pending its sigil while the receipt is held,
    /// the whole proof once the finalisation is ratcheted on
    /// ([`Wallet::handoff`]).
    pub async fn handoff_for(&self, payment: u64) -> Result<CoinHandoff<P>, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        Ok(self.wallet.handoff(
            &transfer.coin_code(),
            self.network.consensus.uniqueness_window,
        )?)
    }

    /// Credit a coin someone sent to this account. Only a coin proof
    /// credits: it verifies offline, its anchor — the sigil's publication
    /// root — is checked to be a root the validator attested or one such a
    /// root extends (this wallet moving up to that root), the coin's time is
    /// placed in this wallet's history, and the coin is credited. The coin's
    /// payee is the sender's statement, checked against this wallet's
    /// addresses; one addressed elsewhere is refused. A coin handed over
    /// pending is checked and kept ([`Self::incoming`]), and credited by
    /// completing its proof once its sigil has landed — tried at once, so a
    /// pending coin whose sigil already landed is credited here. A bare code
    /// is refused: only the sender's account can prove its coin. The spec's
    /// payment-flow steps 5 to 7.
    ///
    /// From [`Origin::Courier`] every new handoff in this wallet's mailboxes
    /// is pulled and credited ([`Receipts`] counts the rest), and whatever
    /// the pull leaves that storage is not known to hold is saved at its
    /// end, a failed save returned as the pull's error; a handoff given
    /// by hand, or a file holding one, is credited, kept or refused as one.
    pub async fn receive(&mut self, origin: Origin<P>) -> Result<Receipts, Error> {
        self.settle().await?;
        match origin {
            Origin::Courier => {
                // Best effort: an acceptance stays owed, and an update due,
                // until it is sent.
                let _ = self.send_replies().await;
                let _ = self.send_contact_updates().await;
                let _ = self.send_declines().await;
                let receipts = self.pull().await;
                self.retry_rotations().await;
                // What the pull changed after its last save, or what a save
                // that failed left in memory, is saved once at its end: the
                // entries it deleted and the answered entries it forgot,
                // also by a pull that takes nothing else or collects no
                // mailbox, so a reopened keyfile does not bring them back. A
                // pull that left the wallet as storage holds it writes
                // nothing. Its own error comes first.
                let saved = self.save_changes().await;
                match (receipts, saved) {
                    (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    (Ok(receipts), Ok(())) => Ok(receipts),
                }
            }
            Origin::Handoff(handoff) => self.receive_by_hand(handoff, None, None).await,
            Origin::Direct(sealed) => self.receive_detached(&sealed).await,
            #[cfg(not(target_arch = "wasm32"))]
            Origin::File(path) => {
                use std::io::Read;
                let mut text = String::new();
                std::fs::File::open(path)
                    .map_err(Error::Io)?
                    .take(DetachedHandoff::MAX_TEXT_BYTES as u64 + 1)
                    .read_to_string(&mut text)
                    .map_err(Error::Io)?;
                let sealed = text.parse().map_err(|_| Error::BadHandoff)?;
                self.receive_detached(&sealed).await
            }
        }
    }

    async fn receive_detached(&mut self, sealed: &DetachedHandoff) -> Result<Receipts, Error> {
        let network = self.network.id();
        let (index, opening) = (0..self.wallet.addresses_issued())
            .find_map(|index| {
                let opening = self.wallet.opening_at(index);
                sealed
                    .is_to(network, opening.mailbox())
                    .then_some((index, opening))
            })
            .ok_or(Error::BadHandoff)?;
        let mailbox = opening.mailbox();
        let key = self.wallet.mailbox_key(index);
        let (handoff, attribution) = sealed
            .open(network, &opening, &key)
            .ok_or(Error::BadHandoff)?;
        let sender = attribution.as_deref().and_then(|attribution| {
            let contacts = self.wallet.contacts();
            let Role::Contact(id) = contacts.role(index) else {
                return None;
            };
            let contact = contacts.get(id)?;
            contact
                .cards()
                .any(|card| {
                    sealed.verifies_attribution(
                        network,
                        mailbox,
                        &key,
                        &card.opening.key,
                        &handoff,
                        attribution,
                    )
                })
                .then_some(id)
        });
        let handoff = match handoff {
            CoinHandoff::Pending(pending) => Handoff::Pending(pending),
            CoinHandoff::Coin(proof) => Handoff::Proof(proof),
        };
        self.receive_by_hand(handoff, Some(At { index, opening }), sender)
            .await
    }

    async fn receive_by_hand(
        &mut self,
        handoff: Handoff<P>,
        mailbox: Option<At>,
        sender: Option<ContactId>,
    ) -> Result<Receipts, Error> {
        let noted = match &handoff {
            Handoff::Pending(pending) => self.note_payer(&pending.coin.coin, sender),
            Handoff::Proof(proof) => self.note_payer(&proof.coin, sender),
            Handoff::Code(_) => None,
        };
        if let Handoff::Pending(pending) = handoff {
            let received = self.keep_pending(*pending, None, mailbox, None).await;
            let received = self.unless_refused(noted, received)?;
            let mut receipts = self.complete_incoming().await?;
            receipts.received.extend(received);
            receipts.pending = self.wallet.incoming().len();
            return Ok(receipts);
        }
        let received = self.receive_handoff(handoff, mailbox, None, None).await;
        let received = self.unless_refused(noted, received)?;
        self.settle_paid_requests().await?;
        Ok(Receipts {
            received: vec![received],
            ..Receipts::default()
        })
    }

    /// Note that the contact `sender`, if any, told this wallet it paid
    /// `coin`, not yet received, before its handoff is taken: whichever save
    /// taking it makes then holds who paid it, also for a coin kept pending
    /// and credited later ([`Contacts::payer`](crate::contacts::Contacts::payer)).
    /// The coin's identifier, if this noted it, for [`Self::unless_refused`].
    fn note_payer(
        &mut self,
        coin: &glass_core::claim::coin::Coin,
        sender: Option<ContactId>,
    ) -> Option<Digest> {
        let from = sender?;
        if self.wallet.has_received(&coin.id()) {
            return None;
        }
        self.wallet
            .contacts_mut()
            .note_payer(coin.seed, from)
            .then_some(coin.seed)
    }

    /// `taken`, the outcome of taking a handoff whose payer
    /// [`Self::note_payer`] noted as `noted`: on an error, the note is taken
    /// back, so a coin never received names no payer.
    fn unless_refused<T>(
        &mut self,
        noted: Option<Digest>,
        taken: Result<T, Error>,
    ) -> Result<T, Error> {
        if taken.is_err()
            && let Some(coin) = noted
        {
            self.wallet.contacts_mut().forget_payer(&coin);
        }
        taken
    }

    async fn receive_handoff(
        &mut self,
        handoff: Handoff<P>,
        mailbox: Option<At>,
        attested: Option<AttestedRoot>,
        note: Option<Vec<u8>>,
    ) -> Result<Received, Error> {
        let proof = match handoff {
            Handoff::Proof(proof) => *proof,
            Handoff::Pending(_) => {
                unreachable!("a pending coin is kept by `receive`, not credited")
            }
            Handoff::Code(_) => return Err(Error::NeedsProof),
        };
        let snapshot = self.wallet.clone();
        let result = self.receive_proof(proof, mailbox, attested, note).await;
        if result.is_err() {
            self.wallet = snapshot;
        }
        result
    }

    /// Credit a coin proof, checking its recipient, that the coin is new and
    /// that its publication root is authenticated before verifying it, as a
    /// proof with no receipt gets no cheaper check.
    ///
    /// `attested` is the publication root's attestation when the caller has
    /// already verified one, as completing a pending coin has: crediting
    /// then asks no service to attest that root again.
    async fn receive_proof(
        &mut self,
        proof: SentCoin<P>,
        mailbox: Option<At>,
        attested: Option<AttestedRoot>,
        note: Option<Vec<u8>>,
    ) -> Result<Received, Error> {
        if self.network.validator.is_none() {
            return Err(Error::MissingConfig(
                "the validator's service key is required: a coin is credited only against a \
                 proof",
            ));
        }
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        let noted = self.check_payee(&proof.coin, mailbox, note.as_deref())?;
        let (note, noted_at) = match noted {
            Some((index, opening)) => (Some(opening), Some(index)),
            None => (note, None),
        };
        if self.wallet.has_received(&proof.coin.id()) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived).into());
        }
        let uniqueness_window = self.network.consensus.uniqueness_window;
        if proof.prepared.uniqueness_window != uniqueness_window {
            return Err(WalletError::CoinProofRejected.into());
        }
        let hash = hash(Untagged, &[&glass_core::wire::encode(&proof)]);
        if self.proofs_seen.failed(&hash) {
            return Err(WalletError::CoinProofRejected.into());
        }
        let (ledger_state, tie) = self.attest_anchor(&proof, attested).await?;
        let amount = proof.coin.amount;
        // Drops any pending coin kept for the same seed.
        let time = self
            .wallet
            .receive_proof_with_note(&proof, &tie, note, noted_at)
            .inspect_err(|error| {
                if *error == WalletError::CoinProofRejected {
                    self.proofs_seen.verify_failed(hash);
                }
            })?;
        // Told as soon as the coin is verified, before anything here waits
        // on a service (the transaction link below), so the time the hook
        // records is when the coin was verified, not after the lookup. The
        // caller puts the wallet back on an error.
        self.receipt_noted(&proof.coin.seed)?;
        let now = self.now();
        let id = self.wallet.last_transfer().expect("just received").id;
        self.wallet.stamp_transfer(id, now);
        let time = StateRoot::of(&time);
        if let Some(txid) = self.locate_sender_publication(&time).await {
            self.wallet.link_received(&time, &txid);
        }
        self.persist().await?;
        self.emit_ledger_state(ledger_state);
        if let Some(transfer) = self.wallet.last_transfer() {
            self.emit(Event::CoinReceived(transfer.clone()));
        }
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(Received {
            from: self.wallet.contacts().payer(&proof.coin.seed),
            amount,
            balance: self.wallet.balance(),
            ledger_state,
            transfer: self.wallet.last_transfer().expect("just received").clone(),
        })
    }

    /// Check the coin's time is a root the validator stands behind, and
    /// place it against the wallet's ledger state: the [`Chain`] the Receive
    /// merges the two by, and the advance it makes, onto the coin's time
    /// when that is newer. Nothing to check when the time is the very root
    /// this wallet already trusts: a coin published there chains it over
    /// itself from its publication's block, the ledger's newest, and any
    /// other coin by a proof a service serves. Otherwise the time is
    /// attested in one of two ways. With an attestation of it, which the caller verified
    /// (`attested`), nothing more is asked of any service about it. Without
    /// one, a current root attested by the validator that extends the one
    /// this wallet holds ([`Proofs::tip`]) must be the time or provably
    /// extend it. If no such root is to be had ([`proofs::inconclusive`]:
    /// the services are out, ahead of the validator or behind this wallet),
    /// or the one named is behind the time and so proves nothing about it,
    /// the time is attested by the root this wallet holds extending it, or
    /// else by the validator itself. The chain is then fetched from the
    /// older of the two roots to the newer ([`Self::chain_to`]).
    ///
    /// [`Chain`]: relations::Chain
    async fn attest_anchor(
        &mut self,
        proof: &SentCoin<P>,
        attested: Option<AttestedRoot>,
    ) -> Result<(LedgerStateAdvance, relations::Chain), Error> {
        let time = proof.time().ok_or(WalletError::CoinProofRejected)?;
        let anchor = StateRoot::of(&time);
        if self.wallet.ledger_state() == anchor {
            let published = proof
                .landing
                .as_ref()
                .filter(|landing| landing.published_at == time)
                .and_then(|landing| {
                    let block = &landing.inclusion.block;
                    History::reflexive_extension(&block.history_proof, &block.leaf())
                });
            let chain = match published {
                Some(proof) => relations::Chain::Extends(proof),
                None => {
                    let proofs = self.proofs()?.ok_or(Error::MissingConfig(
                        "vrpc and validator_url are required: a coin finalised in the ledger \
                         this wallet holds is chained to it by a proof a service serves",
                    ))?;
                    self.chain_to(&proofs, &time).await?.0
                }
            };
            return Ok((LedgerStateAdvance::Unchanged, chain));
        }
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc and validator_url are required: the coin's anchor is not the root this wallet \
             trusts, so it has to be checked against a validator-signed root that extends it",
        ))?;
        // A time the root this wallet holds extends was attested by the
        // chain that places it.
        if let Some(chain) = self.attest_time(&proofs, proof, &anchor, attested).await? {
            return Ok((
                LedgerStateAdvance::Unchanged,
                relations::Chain::Within(chain),
            ));
        }
        let (chain, via) = self.chain_to(&proofs, &time).await?;
        let advance = match chain {
            relations::Chain::Extends(_) => LedgerStateAdvance::Advanced { to: anchor, via },
            relations::Chain::Within(_) => LedgerStateAdvance::Unchanged,
        };
        Ok((advance, chain))
    }

    /// [`Self::attest_anchor`]'s attestation of the coin's time `anchor`:
    /// the consistency proof from it to the root this wallet holds when that
    /// is what attested it.
    async fn attest_time(
        &self,
        proofs: &Proofs,
        proof: &SentCoin<P>,
        anchor: &StateRoot,
        attested: Option<AttestedRoot>,
    ) -> Result<Option<HistoryExtension>, Error> {
        let unattested = || {
            Error::InvalidProof(
                "the sender's anchor is neither a root the validator attested nor one it \
                 extends — not crediting",
            )
        };
        // An attestation of the time itself attests it.
        if attested.is_some_and(|attested| attested.root() == *anchor) {
            return Ok(None);
        }
        let consistency = match proofs.tip(&self.wallet.ledger_state()).await {
            Ok(extension) if extension.tip.root() == *anchor => return Ok(None),
            Ok(extension) => match proofs.consistency(anchor, &extension.tip.root()).await {
                Ok((consistency, _)) => Ok((extension, consistency)),
                // No service chains the anchor to this tip: a wallet whose
                // services are all behind the archive that verified the
                // publication holds a root older than the anchor.
                Err(e @ Error::Pruned(_)) => Err(e),
                Err(e) => return Err(e),
            },
            Err(e) if proofs::inconclusive(&e) => Err(e),
            Err(e) => return Err(e),
        };
        match consistency {
            Ok((extension, consistency)) => proof
                .anchor_is_attested(&extension.tip, &consistency)
                .then_some(None)
                .ok_or_else(unattested),
            // An anchor the root this wallet holds already extends needs no
            // attestation: the wallet took that root attested, and the
            // anchor is part of its history. Otherwise the validator is
            // asked to attest the anchor itself.
            Err(_) => match self.chain_from(proofs, anchor).await {
                Some(chain) => Ok(Some(chain)),
                None => proofs.attest(anchor).await.map(|_| None),
            },
        }
    }

    /// The consistency proof from `root` to the root this wallet holds, from
    /// any service and verified: what shows the held root extends `root`.
    /// `None` if no service shows it.
    async fn chain_from(&self, proofs: &Proofs, root: &StateRoot) -> Option<HistoryExtension> {
        let held = self.wallet.ledger_state();
        let (chain, _) = proofs.consistency(root, &held).await.ok()?;
        History::verify_consistency(&held.digest(), &root.digest(), &chain).then_some(chain)
    }

    /// The publisher's status.
    pub async fn status(&self) -> Result<PublisherStatus, Error> {
        WalletService::publisher_status(&self.network, self.transport.clone()).await
    }

    /// The proof services, if a vRPC and a validator (its service key and
    /// its endpoint) are all configured; `None` with neither endpoint,
    /// whether or not the key is set. One endpoint without the other, or
    /// both without the key, is a configuration error.
    fn proofs(&self) -> Result<Option<Proofs>, Error> {
        Self::proofs_for(&self.network, &self.transport)
    }

    fn proofs_for(network: &Network, transport: &SharedTransport) -> Result<Option<Proofs>, Error> {
        match (&network.vrpc, network.validator, &network.validator_url) {
            (Some(vrpc), Some(validator), Some(validator_url)) => Ok(Some(Proofs::new(
                VrpcClient::with_transport(vrpc, network.consensus, transport.clone()),
                network.archive.as_ref().map(|url| {
                    ArchiveClient::with_transport(url, network.consensus, transport.clone())
                }),
                ValidatorClient::with_transport(
                    validator_url,
                    validator,
                    network.consensus,
                    network.id(),
                    transport.clone(),
                ),
            ))),
            // No proof service at all: a wallet working offline needs no
            // service key.
            (None, _, None) => Ok(None),
            _ => Err(Error::MissingConfig(
                "vrpc and validator_url must be configured together, with the validator's \
                 service key",
            )),
        }
    }

    /// Save the wallet, as its next revision, and mark its backup due.
    async fn persist(&mut self) -> Result<(), Error> {
        self.wallet.count_revision();
        self.save_snapshot(&self.wallet.to_keyfile()).await
    }

    /// Settle a payment in doubt ([`Self::settle`]) and save the wallet
    /// unless storage holds it as it is ([`Self::save_changes`]): what every
    /// names and tips call does first, so that a call retried after a failed
    /// save saves the change it kept in memory before it reports anything
    /// done, rather than find it made and skip it.
    pub(crate) async fn save_settled(&mut self) -> Result<(), Error> {
        self.settle().await?;
        self.save_changes().await
    }

    /// [`Self::persist`] a change just made to the wallet, which was
    /// `before` without it. If the save fails, the change is undone here as
    /// well, so this process does not go on from a balance or a coin that a
    /// reload would not have, and the caller's retry starts from what is
    /// stored.
    ///
    /// A failed save does not say what is in storage: a keyfile can be
    /// replaced and the failure come after, from making it durable. So the
    /// change is undone only when storage, read back
    /// ([`Self::save_bytes`]), holds another keyfile; it is kept when storage
    /// holds it, or when nothing is known of what storage holds: a reload
    /// may then find it, and undoing it here would let a retry make it
    /// twice. A keyfile read back may not be durable, so nothing that waits
    /// for a save (a reply, a courier entry's deletion, a decline) goes
    /// ahead on it until a later save succeeds, and a backup uploads what
    /// storage holds, never the change kept here unsaved.
    async fn persist_or_restore(&mut self, before: Wallet<P>) -> Result<(), Error> {
        self.wallet.count_revision();
        let keyfile = self.wallet.to_keyfile();
        let Err(e) = self.save_snapshot(&keyfile).await else {
            return Ok(());
        };
        if self
            .committed
            .as_ref()
            .is_some_and(|committed| committed.keyfile != keyfile)
        {
            self.wallet = before;
            // The record of what an introduction pushed out of the list
            // carried is undone with it: the introduction is listed again.
            if let Some(listed) = self.listed_before.take() {
                self.introductions = listed;
            }
        }
        Err(e)
    }

    /// Whether these are the exact bytes this session last opened or saved.
    /// A browser refresh that released the wallet while awaiting a response
    /// checks the current shared keyfile before applying that response.
    pub fn matches_committed_keyfile(&self, keyfile: &[u8]) -> bool {
        self.committed_as(keyfile).is_some()
    }

    /// Whether storage holds `keyfile`, the wallet's as it is: `Some` when it
    /// is the keyfile committed, saying whether a save that succeeded wrote
    /// it.
    fn committed_as(&self, keyfile: &[u8]) -> Option<bool> {
        self.committed
            .as_ref()
            .filter(|committed| committed.keyfile == keyfile)
            .map(|committed| committed.durable)
    }

    fn read_keyfile(&self, bytes: &[u8]) -> Result<Wallet<P>, WalletError> {
        Wallet::from_keyfile_with_prover(bytes, self.wallet.prover().clone())
    }

    /// [`Self::persist`] the wallet unless it is the keyfile committed, as a
    /// pull does at its end: a wallet storage reads back but that no save
    /// is known to have written is left as it is, so confirming it writes
    /// nothing another session reads as newer.
    async fn save_changes(&mut self) -> Result<(), Error> {
        if self.committed_as(&self.wallet.to_keyfile()).is_none() {
            self.persist().await?;
        }
        Ok(())
    }

    /// Make sure storage is known to hold the wallet as it is, saving it
    /// unless it is: what waits for a durable save (a reply posted, a
    /// decline sent, a courier entry deleted, a backup uploaded) calls this
    /// first and does not go ahead when it fails. A wallet that is the keyfile committed but not
    /// known durable (opened, or after a save that failed) is saved as those
    /// same bytes, with no new revision: confirming it changes nothing
    /// another session reads.
    pub(super) async fn ensure_saved(&mut self) -> Result<(), Error> {
        let keyfile = self.wallet.to_keyfile();
        match self.committed_as(&keyfile) {
            Some(true) => Ok(()),
            Some(false) => self.save_bytes(&keyfile).await,
            None => self.persist().await,
        }
    }

    /// [`Self::save_bytes`] a change, making the backup due once storage
    /// holds it: saved, or read back after a save that failed.
    async fn save_snapshot(&mut self, snapshot: &[u8]) -> Result<(), Error> {
        let saved = self.save_bytes(snapshot).await;
        if self.committed_as(snapshot).is_some() {
            self.backup_due = true;
            self.backup_too_large = false;
        }
        saved
    }

    /// Save `snapshot`, the wallet's keyfile as it is, and commit it once
    /// the save succeeds. A save that fails says nothing of what storage
    /// holds (the snapshot, the keyfile committed before, or, written by
    /// another session, neither), so storage is read back, and what it holds
    /// is committed, not known durable. When it cannot be read, holds no
    /// keyfile, or one that is no wallet under this service's prover (the one
    /// it opened the wallet with), nothing is known committed until a
    /// save succeeds: a backup waits, and a step that waits for a durable save
    /// saves first. While an entry is taken, a save storage is known to hold
    /// moves its rollback point here. Refused while a payment is in doubt,
    /// unless storage holds its sigil ([`Self::check_sign_settled`]).
    async fn save_bytes(&mut self, snapshot: &[u8]) -> Result<(), Error> {
        self.check_sign_settled().await?;
        let saved = self.storage.save(snapshot).await;
        self.settle_save(snapshot, saved).await
    }

    /// Save `next`, a change made on a copy of the wallet, as the wallet's
    /// next revision, and install it as the running wallet only once
    /// storage holds it: saved, or read back after a save that failed. A
    /// save storage does not hold, or that its caller stops waiting for,
    /// leaves the running wallet as storage is known to hold it, so nothing
    /// it shows is a state a reload might not find. The revision is
    /// counted on the running wallet too, before the write: whatever is
    /// saved next is a later revision than a keyfile this may have left in
    /// storage. While it is not known whether storage holds the copy, its
    /// revision is kept, and settled before the next save
    /// ([`Self::settle_lightning`]). As [`Self::save_snapshot`] otherwise.
    async fn persist_installing(&mut self, mut next: Wallet<P>) -> Result<(), Error> {
        self.check_sign_settled().await?;
        self.wallet.count_revision();
        next.count_revision();
        let keyfile = next.to_keyfile();
        self.lightning_in_doubt = Some(next.revision());
        let saved = self.storage.save(&keyfile).await;
        let saved = self.settle_save(&keyfile, saved).await;
        if self.committed_as(&keyfile).is_some() {
            self.wallet = next;
            if let Some(checkpoint) = &mut self.checkpoint {
                checkpoint.clone_from(&self.wallet);
            }
            self.backup_due = true;
            self.backup_too_large = false;
        }
        // Unknown only while storage could not be read back.
        if self.committed.is_some() {
            self.lightning_in_doubt = None;
        }
        saved
    }

    /// What a save of `snapshot` that answered `saved` leaves committed
    /// ([`Self::save_bytes`]).
    async fn settle_save(
        &mut self,
        snapshot: &[u8],
        saved: Result<(), StorageError>,
    ) -> Result<(), Error> {
        self.committed = match &saved {
            Ok(()) => Some(Committed {
                keyfile: snapshot.to_vec(),
                balance: self.wallet.balance(),
                durable: true,
            }),
            Err(_) => match self.storage.load().await {
                Ok(Some(stored)) if stored == snapshot => Some(Committed {
                    keyfile: stored,
                    balance: self.wallet.balance(),
                    durable: false,
                }),
                Ok(Some(stored)) => self.read_keyfile(&stored).ok().map(|saved| Committed {
                    balance: saved.balance(),
                    keyfile: stored,
                    durable: false,
                }),
                _ => None,
            },
        };
        if self.committed_as(snapshot).is_some()
            && let Some(checkpoint) = &mut self.checkpoint
        {
            checkpoint.clone_from(&self.wallet);
        }
        saved?;
        self.unmade_unsaved = false;
        self.unsaved_sign = None;
        self.sign_in_doubt = None;
        Ok(())
    }

    /// Save a payment the running wallet unmade after its caller stopped
    /// waiting ([`ActivePayment`]), before anything else spends from or
    /// backs up the balance. The caller may have stopped inside the save
    /// that dropped the payment's record, after storage wrote it: storage
    /// would then hold the coin with no record, and a reopen would keep it
    /// though nobody was told it was made. Saved here, storage agrees with
    /// the running wallet: the payment was not made.
    ///
    /// A payment whose caller stopped while its freshly signed sigil was
    /// being saved is settled the same way, by what storage holds
    /// ([`Self::sign_in_doubt`]): a sigil storage wrote stands, as after a
    /// process killed once its sigil was saved, and the next `pay` is
    /// refused once, naming it; a sigil storage does not hold went nowhere,
    /// and the payment is unmade and saved so. Storage that cannot be read
    /// leaves the question open, and the call fails.
    ///
    /// Every call that can save the wallet settles first, so nothing it does
    /// rests on a payment still in doubt, and no save writes that payment's
    /// sigil until storage is known to hold it ([`Self::save_snapshot`]).
    /// The question stays on the service until storage has answered, so a
    /// caller that stops waiting for the read leaves it for the next call.
    async fn settle(&mut self) -> Result<(), Error> {
        self.settle_lightning().await?;
        if self.sign_in_doubt.is_some() {
            let signed = self.sigil_stored().await?;
            if let Some(unsigned) = self.sign_in_doubt.take()
                && !signed
            {
                self.wallet = *unsigned;
                if self.unmake_interrupted() {
                    self.unmade_unsaved = true;
                }
            }
        }
        if self.unmade_unsaved {
            self.persist().await?;
        }
        Ok(())
    }

    /// Whether storage holds the sigil the running wallet is waiting to
    /// land, read with the configured prover as a reopen would. A keyfile
    /// that does not decode leaves it unknown
    /// (`Error::PaymentOutcomeUncertain`), never "not held".
    async fn sigil_stored(&self) -> Result<bool, Error> {
        let Some(bytes) = self.storage.load().await? else {
            return Ok(false);
        };
        let stored = self
            .read_keyfile(&bytes)
            .map_err(|_| Error::PaymentOutcomeUncertain)?;
        Ok(stored.pending_sigil().is_some()
            && stored.pending_sigil() == self.wallet.pending_sigil())
    }

    /// Refuse to save while a payment is in doubt ([`Self::settle`]) unless
    /// storage already holds its sigil: a save that wrote it would make a
    /// payment its caller stopped before it was stored.
    async fn check_sign_settled(&mut self) -> Result<(), Error> {
        if self.sign_in_doubt.is_none() {
            return Ok(());
        }
        if !self.sigil_stored().await? {
            return Err(Error::PaymentOutcomeUncertain);
        }
        self.sign_in_doubt = None;
        Ok(())
    }

    /// [`Self::persist_metadata`] a change just made to the wallet, which was
    /// `before` without it, undoing it as [`Self::persist_or_restore`] does
    /// when the save fails and storage holds another keyfile.
    async fn persist_metadata_or_restore(&mut self, before: Wallet<P>) -> Result<(), Error> {
        self.wallet.count_revision();
        let keyfile = self.wallet.to_keyfile();
        let Err(e) = self.save_bytes(&keyfile).await else {
            return Ok(());
        };
        if self
            .committed
            .as_ref()
            .is_some_and(|committed| committed.keyfile != keyfile)
        {
            self.wallet = before;
        }
        Err(e)
    }

    /// Save local display metadata without scheduling a backup upload.
    /// Revision still advances so the next real change can replace an older backup.
    async fn persist_metadata(&mut self) -> Result<(), Error> {
        self.check_sign_settled().await?;
        self.wallet.count_revision();
        self.save_bytes(&self.wallet.to_keyfile()).await
    }
}

/// A `pay` or `withdraw` under way on a live service. Dropping the future
/// that holds it (a caller that stops waiting) releases the service's
/// borrow: an unsigned payment it saved is then unmade before another call
/// can change or save the wallet, as a reopened wallet would. If it stopped
/// while the save of a sigil it signed was under way, storage may or may not
/// hold that sigil: the next call reads it back before going on
/// ([`WalletService::settle`]). Once the call has returned its record is
/// gone, and this does nothing.
struct ActivePayment<'a, P: AccountProver>(&'a mut WalletService<P>);

impl<'a, P: AccountProver> ActivePayment<'a, P> {
    fn start(service: &'a mut WalletService<P>) -> Self {
        service.unsaved_sign = None;
        Self(service)
    }
}

impl<P: AccountProver> Drop for ActivePayment<'_, P> {
    fn drop(&mut self) {
        if let Some(unsigned) = self.0.unsaved_sign.take() {
            self.0.sign_in_doubt = Some(unsigned);
        } else if self.0.unmake_interrupted() {
            self.0.unmade_unsaved = true;
        }
    }
}

/// Refuse a courier URL that a request could not name.
/// The services proved with [`Mock`], the one prover there is: each
/// constructor below makes or loads its account with [`Mock`] under the
/// network's consensus window, or under the window a keyfile or backup
/// carries, which [`Network::check`] then matches to the network's.
impl WalletService {
    /// The publisher's status, without a wallet.
    pub async fn publisher_status(
        network: &Network,
        transport: SharedTransport,
    ) -> Result<PublisherStatus, Error> {
        Ok(
            PublisherClient::with_transport(&network.publisher, transport)
                .status()
                .await?,
        )
    }

    /// Create a new wallet in `storage`, proved with [`Mock`]; see
    /// [`Self::create_with_prover`].
    pub async fn create(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Result<(Self, Created), Error> {
        let prover = mock_of(&network)?;
        Self::create_with_prover(network, transport, storage, prover).await
    }

    /// Open the wallet in `storage`, decided by [`Mock`] under the window its
    /// account proof carries; see [`Self::open_with_prover`].
    pub async fn open(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Result<Self, Error> {
        mock_of(&network)?;
        Self::open_loaded(network, transport, storage, Wallet::from_keyfile).await
    }

    /// Restore from the backup courier with [`Mock`]; see
    /// [`Self::restore_with_prover`].
    pub async fn restore(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        words: &str,
    ) -> Result<Self, Error> {
        mock_of(&network)?;
        Self::restore_loaded(network, transport, storage, words, Wallet::from_backup).await
    }

    /// The service for the account `gift` names, with [`Mock`]; see
    /// [`Self::open_gift_with_prover`].
    pub async fn open_gift(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        gift: &Gift,
    ) -> Result<Self, Error> {
        let prover = mock_of(&network)?;
        Self::open_gift_loaded(
            network,
            transport,
            storage,
            gift,
            prover,
            Wallet::from_keyfile,
        )
        .await
    }

    /// Where `gift` stands, with [`Mock`]; see
    /// [`Self::gift_status_with_prover`].
    pub async fn gift_status(
        network: &Network,
        transport: SharedTransport,
        gift: &Gift,
    ) -> Result<GiftStatus, Error> {
        let prover = mock_of(network)?;
        Self::gift_status_with_prover(network, transport, gift, prover).await
    }
}

/// The mock prover at `network`'s window, for the [`Mock`] constructors
/// above: refused on a network whose proofs are not Mock's.
fn mock_of(network: &Network) -> Result<Mock, Error> {
    if network.consensus.proof_system != ProofSystem::Mock {
        return Err(Error::MissingConfig(
            "this network's proofs are not Mock's: use its prover (the `_with_prover` constructors)",
        ));
    }
    Ok(Mock {
        uniqueness_window: network.consensus.uniqueness_window,
    })
}

fn check_courier_url(url: &str) -> Result<(), Error> {
    if is_courier_url(url) {
        Ok(())
    } else {
        Err(Error::Request(RequestError::Malformed(
            "courier is not a courier URL",
        )))
    }
}

/// A DA transaction id as a node serves it: 32 bytes of hex. What a node
/// serves is stored in the keyfile and its backup, so nothing else is kept.
fn is_txid(txid: &str) -> bool {
    txid.len() == 64 && txid.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(not(target_arch = "wasm32"))]
fn default_clock() -> Option<SharedClock> {
    Some(Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }))
}

#[cfg(target_arch = "wasm32")]
fn default_clock() -> Option<SharedClock> {
    Some(Arc::new(|| (js_sys::Date::now() / 1000.0) as u64))
}

/// The wallet's record of how the bridge settled a claim, if it has.
fn outcome_of(state: &bridge::ClaimState) -> Option<WithdrawalOutcome> {
    match state {
        bridge::ClaimState::Acknowledged => None,
        bridge::ClaimState::PayoutRecorded { payout } => Some(WithdrawalOutcome::Recorded {
            recorded_at: payout.recorded_at,
        }),
        bridge::ClaimState::Expired => Some(WithdrawalOutcome::Expired),
        bridge::ClaimState::Rejected { reason } => {
            Some(WithdrawalOutcome::Rejected(reason.clone()))
        }
    }
}

/// Whether `text` reads as a Lightning address, `name@domain`: what is
/// sent to the Lightning payout service as one rather than as an invoice.
fn is_lightning_address(text: &str) -> bool {
    match text.split_once('@') {
        Some((name, domain)) => {
            !name.is_empty()
                && domain.contains('.')
                && !text.chars().any(|c| c.is_whitespace() || c.is_control())
        }
        None => false,
    }
}

/// The payouts to ask one payout service about
/// ([`WalletService::lightning_status_requests`]).
#[derive(Debug, Clone)]
pub struct LightningStatusRequest {
    /// The service's URL, as the payments recorded it.
    pub service: String,
    pub client: PayoutClient,
    pub lookups: Vec<LightningLookup>,
}

/// One Lightning payment to ask its payout service about.
#[derive(Debug, Clone)]
pub struct LightningLookup {
    /// The payment's id in this wallet ([`LightningPayment::payout`]).
    pub payout: String,
    /// The withdrawal id the service knows it by
    /// ([`Wallet::lightning_withdrawal`]).
    pub withdrawal: String,
    /// The refund address (hex) that tells its coin from others paid under
    /// the id ([`PayoutClient::payout_to`]), where there can be others.
    pub refund: Option<String>,
    /// Whether its refund was pending when requested.
    pub was_refunding: bool,
}

/// What a payout service said of one payout ([`fetch_lightning_statuses`]),
/// for [`WalletService::apply_lightning_statuses`]: `None` for one it holds
/// none of.
#[derive(Debug)]
pub struct LightningStatusAnswer {
    /// Whether this lookup started after the wallet recorded a pending refund.
    pub was_refunding: bool,
    /// The URL of the service asked.
    pub service: String,
    /// The payment's id in this wallet ([`LightningPayment::payout`]).
    pub id: String,
    pub status: Result<Option<lightning::PayoutStatus>, lightning::ClientError>,
}

/// How many payout lookups [`fetch_lightning_statuses`] has out at once.
const LIGHTNING_LOOKUPS_AT_ONCE: usize = 8;

/// Ask each service of `requests` where each of its payouts stands
/// ([`WalletService::lightning_status_requests`]); nothing of the wallet is
/// held while it waits. Up to [`LIGHTNING_LOOKUPS_AT_ONCE`] lookups are out
/// at once, the next starting as soon as any is answered, so a service that
/// does not answer holds the batch up for about one request timeout per
/// that many of its lookups, not one per lookup, and the other services'
/// lookups are made meanwhile. The answers come in the order they arrive.
pub async fn fetch_lightning_statuses(
    requests: Vec<LightningStatusRequest>,
) -> Vec<LightningStatusAnswer> {
    use futures_util::stream::{self, StreamExt};
    let lookups = requests.into_iter().flat_map(|request| {
        let LightningStatusRequest {
            service,
            client,
            lookups,
        } = request;
        lookups.into_iter().map(move |lookup| {
            let service = service.clone();
            let client = client.clone();
            async move {
                let status = client
                    .payout_to(&lookup.withdrawal, lookup.refund.as_deref())
                    .await;
                LightningStatusAnswer {
                    was_refunding: lookup.was_refunding,
                    service,
                    id: lookup.payout,
                    status,
                }
            }
        })
    });
    stream::iter(lookups)
        .buffer_unordered(LIGHTNING_LOOKUPS_AT_ONCE)
        .collect()
        .await
}

/// Whether payment requests `a` and `b` ask the same payment of the same
/// payee: all they say but the nonce and the signature over it, which a
/// service signing its standing request again on a restart renews. The
/// identity included: a noted payment pays the address its note derives
/// under it ([`PaymentRequest::address_for`]). Every field is named, so one
/// added later is compared or skipped on purpose.
fn same_terms(a: &PaymentRequest, b: &PaymentRequest) -> bool {
    let PaymentRequest {
        chain,
        network,
        opening,
        courier,
        amount,
        memo,
        nonce: _,
        card,
        identity,
        signature: _,
        unknown,
    } = a;
    *chain == b.chain
        && *network == b.network
        && *opening == b.opening
        && *courier == b.courier
        && *amount == b.amount
        && *memo == b.memo
        && *card == b.card
        && *identity == b.identity
        && *unknown == b.unknown
}

/// Bring `wallet`'s record of withdrawal `payout`, still recorded, up to date with
/// its history. A named unpaid record keeps its original instructions for retry.
fn settle_record<P: AccountProver>(wallet: &mut Wallet<P>, payout: &str) {
    let Some(record) = wallet
        .lightning_payments()
        .iter()
        .find(|p| p.payout == payout && p.state == LightningState::Recorded)
    else {
        return;
    };
    let named = record.intent.is_some();
    if let Some(id) = sent_under(wallet, &lightning_intent(payout)) {
        let record = wallet.lightning_payment_mut(payout).expect("listed");
        record.payment = Some(id);
        record.state = LightningState::Sending;
    } else if !named {
        wallet.drop_unpaid_lightning(payout);
    }
}

/// The history id of `wallet`'s sent payment made under `intent`, if any.
fn sent_under<P: AccountProver>(wallet: &Wallet<P>, intent: &str) -> Option<u64> {
    wallet
        .history()
        .iter()
        .find(|t| t.direction == Direction::Sent && t.intent.as_deref() == Some(intent))
        .map(|t| t.id)
}

/// Take over from `theirs`, a Lightning payment in a backup `wallet` is about
/// to replace ([`WalletService::take_over`]), the state it holds if that is
/// further along than `wallet`'s record of the same payment, as the
/// service's later word would move it ([`LightningState::yields_to`]), but
/// strictly forward ([`LightningState::progress`]): sending, lost and kept
/// replace one another only on the service's own answer, which the next
/// refresh asks for, and an earlier copy's word is no later than this one's.
/// So a payment paid or refunded there is never left sending here, and
/// nothing moves a final state. It must be the same payment: the same
/// withdrawal at the same service, under the same terms (destination,
/// amount, network, request, refund, salt and intent), made here (its
/// payment in this wallet's history), so the evidence is of what this
/// wallet paid. A backup opens only under this wallet's seed, so its own
/// copy wrote it, which keeps a payment paid only on evidence it verified;
/// the paid state is verified again all the same ([`verify_paid`]): the
/// invoice is of the payment's network and amount, under the address's
/// metadata, and the preimage is its payment hash's. A payment only the
/// backup holds is not taken: one made there is in its sent coins, which a
/// later state holds too ([`Wallet::precedes`]), so its record, saved
/// before the payment, is here as well; one never made there pays nothing.
/// True if the record changed.
fn take_over_lightning<P: AccountProver>(
    wallet: &mut Wallet<P>,
    theirs: &LightningPayment,
) -> bool {
    let terms = |p: &LightningPayment| LightningPayment {
        payment: None,
        state: LightningState::Recorded,
        reason: None,
        ..p.clone()
    };
    let Some(ours) = wallet
        .lightning_payments()
        .iter()
        .find(|p| p.payout == theirs.payout)
    else {
        return false;
    };
    if terms(ours) != terms(theirs)
        || theirs.state.progress() <= ours.state.progress()
        || !ours.state.yields_to(&theirs.state)
    {
        return false;
    }
    let Some(made) = ours
        .payment
        .or_else(|| sent_under(wallet, &lightning_intent(&ours.payout)))
    else {
        return false;
    };
    let (state, reason) = match &theirs.state {
        LightningState::Paid {
            invoice,
            preimage,
            fee_msat,
        } => {
            let status = lightning::PayoutStatus {
                id: ours.payout.clone(),
                state: "paid".into(),
                amount: ours.amount.0,
                destination: match &ours.to {
                    LightningDestination::Address {
                        address,
                        metadata_hash,
                    } => Some(lightning::Destination::Address {
                        address: address.clone(),
                        metadata_hash: hex::encode(metadata_hash),
                    }),
                    LightningDestination::Invoice { .. } => None,
                },
                invoice: Some(invoice.clone()),
                preimage: Some(hex::encode(preimage)),
                fee_msat: Some(*fee_msat),
                reason: None,
                refund: None,
            };
            match verify_paid(ours, &status) {
                Some(paid) => paid,
                None => return false,
            }
        }
        state => (state.clone(), theirs.reason.clone()),
    };
    let record = wallet
        .lightning_payment_mut(&theirs.payout)
        .expect("found above");
    record.payment = Some(made);
    record.state = state;
    record.reason = reason;
    true
}

/// Why a token this wallet gave another withdrawal is not taken for a new one.
const TOKEN_IN_USE: &str = "this wallet has it for another withdrawal";

/// Why the token of a Lightning payment that came back is not taken on-chain.
const TOKEN_LIGHTNING_ONLY: &str =
    "it was used for a Lightning payment that came back, and is good only for another";

/// The intent a Lightning payment's Glass payment is made under
/// ([`Recipient::intent`]): it names the withdrawal, so the payment is found again
/// after a lost answer, and a second `pay` for the same withdrawal pays nothing.
fn lightning_intent(payout: &str) -> String {
    format!("lightning:{payout}")
}

/// The paid state the service's `status` evidences for `payment`, if it
/// verifies against what it paid for ([`WalletService::apply_lightning_statuses`]).
fn verify_paid(
    payment: &LightningPayment,
    status: &lightning::PayoutStatus,
) -> Option<(LightningState, Option<String>)> {
    let network = payment.network.parse().ok()?;
    let invoice = parse_lightning_invoice(status.invoice.as_deref()?, Some(network), 0).ok()?;
    let msat = payment.amount.0.checked_mul(1_000)?;
    match &payment.to {
        // The invoice pasted, which may name no amount.
        LightningDestination::Invoice { invoice: asked } => {
            if *asked != invoice.invoice || invoice.amount_msat.is_some_and(|m| m != msat) {
                return None;
            }
        }
        // An invoice the address's service made for exactly the amount,
        // under the metadata it was paid with.
        LightningDestination::Address { metadata_hash, .. } => {
            if invoice.amount_msat != Some(msat)
                || invoice
                    .description_hash
                    .is_some_and(|hash| hash != *metadata_hash)
            {
                return None;
            }
        }
    }
    // The service says where it paid, and that is where the instructions
    // said: two addresses can share metadata, so an invoice that fits does
    // not show the payee, and a status naming another, or none for an
    // address, is no evidence of this payment.
    match (&payment.to, &status.destination) {
        // A pasted invoice is its own evidence: it is the very invoice
        // paid. An address is not: an invoice of the amount need not commit
        // to the address's metadata, so the status must say it paid there.
        (LightningDestination::Invoice { .. }, None) => {}
        (
            LightningDestination::Address {
                address,
                metadata_hash,
            },
            Some(lightning::Destination::Address {
                address: paid,
                metadata_hash: paid_hash,
            }),
        ) if paid.eq_ignore_ascii_case(address) && *paid_hash == hex::encode(metadata_hash) => {}
        (
            LightningDestination::Invoice { invoice: asked },
            Some(lightning::Destination::Invoice { invoice: paid, .. }),
        ) if paid == asked => {}
        _ => return None,
    }
    let mut preimage = [0u8; 32];
    hex::decode_to_slice(status.preimage.as_deref()?, &mut preimage).ok()?;
    if !invoice.verifies_preimage(&preimage) {
        return None;
    }
    Some((
        LightningState::Paid {
            invoice: invoice.invoice,
            preimage,
            fee_msat: status.fee_msat.unwrap_or(0),
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Chain;
    use crate::storage::MemoryStorage;
    use crate::transport::ReqwestTransport;
    use glass_core::claim::coin::Coin;
    use rand::rngs::StdRng;

    /// A payout's status is taken as paid only for an invoice of the
    /// payment's network that names its amount (an address's) or is the very
    /// invoice pasted, with a preimage of its hash.
    #[test]
    fn a_paid_status_is_bound_to_the_payment() {
        use glass_core::claim::withdrawal::L1Network;
        let invoice = |network, amount| {
            glass_core::testing::lightning_invoice(network, [7; 32], 1_700_000_000, 3_600, amount)
        };
        let payment = |to| LightningPayment {
            fee_cap_sats: 0,
            payout: "p".into(),
            to,
            amount: Value(5),
            network: "signet".into(),
            service: "https://payouts.test".into(),
            request: String::new(),
            refund: String::new(),
            salt: String::new(),
            intent: None,
            payment: Some(0),
            state: LightningState::Sending,
            reason: None,
        };
        let to = |address: &str, metadata: &str| lightning::Destination::Address {
            address: address.into(),
            metadata_hash: lightning::Instructions::metadata_hash(metadata),
        };
        let paid_to = |destination, invoice: &str, preimage: [u8; 32]| lightning::PayoutStatus {
            id: "p".into(),
            state: "paid".into(),
            amount: 5,
            destination,
            invoice: Some(invoice.into()),
            preimage: Some(hex::encode(preimage)),
            fee_msat: Some(0),
            reason: None,
            refund: None,
        };
        let status =
            |invoice: &str, preimage: [u8; 32]| paid_to(Some(to("a@b.c", "[]")), invoice, preimage);
        let address = payment(LightningDestination::Address {
            address: "a@b.c".into(),
            metadata_hash: glass_core::lightning::lnurl_metadata_hash("[]"),
        });
        let named = invoice(L1Network::Signet, Some(5_000));
        assert!(verify_paid(&address, &status(&named, [7; 32])).is_some());
        assert!(
            verify_paid(&address, &status(&named, [6; 32])).is_none(),
            "preimage"
        );
        let mainnet = invoice(L1Network::Bitcoin, Some(5_000));
        assert!(
            verify_paid(&address, &status(&mainnet, [7; 32])).is_none(),
            "network"
        );
        let other = invoice(L1Network::Signet, Some(6_000));
        assert!(
            verify_paid(&address, &status(&other, [7; 32])).is_none(),
            "amount"
        );
        let amountless = invoice(L1Network::Signet, None);
        assert!(
            verify_paid(&address, &status(&amountless, [7; 32])).is_none(),
            "an address's invoice names its amount"
        );
        // A pasted invoice is paid only as itself, amountless or not.
        let pasted = payment(LightningDestination::Invoice {
            invoice: amountless.clone(),
        });
        let pasted_to = |paid: &str, invoice: &str| {
            let destination = lightning::Destination::Invoice {
                invoice: paid.into(),
                payment_hash: String::new(),
                expires_at: 0,
            };
            paid_to(Some(destination), invoice, [7; 32])
        };
        assert!(verify_paid(&pasted, &pasted_to(&amountless, &amountless)).is_some());
        assert!(verify_paid(&pasted, &pasted_to(&named, &named)).is_none());
        // A status that says where it paid is evidence only of a payment
        // there: another address (of the same metadata even), other
        // metadata, or another kind of destination is not this payment's.
        for (other, why) in [
            (to("mallory@b.c", "[]"), "address"),
            (to("a@b.c", "[[]]"), "metadata"),
        ] {
            assert!(
                verify_paid(&address, &paid_to(Some(other), &named, [7; 32])).is_none(),
                "{why}"
            );
        }
        assert!(verify_paid(&address, &pasted_to(&named, &named)).is_none());
        assert!(verify_paid(&pasted, &status(&amountless, [7; 32])).is_none());
        assert!(
            verify_paid(&address, &paid_to(Some(to("A@B.C", "[]")), &named, [7; 32])).is_some()
        );
        // An address's status that does not say is no evidence; a pasted
        // invoice's is, being the very invoice.
        assert!(verify_paid(&address, &paid_to(None, &named, [7; 32])).is_none());
        assert!(verify_paid(&pasted, &paid_to(None, &amountless, [7; 32])).is_some());
    }

    /// A backup being replaced gives a Lightning payment its state only if
    /// that is further along, of the same payment, and, paid, on evidence
    /// that verifies: never a step back, a state of another payment's terms,
    /// or a preimage that is not its invoice's.
    #[test]
    fn a_backup_gives_a_lightning_payment_only_a_further_verified_state() {
        use glass_core::claim::withdrawal::L1Network;
        let invoice = glass_core::testing::lightning_invoice(
            L1Network::Signet,
            [7; 32],
            1_700_000_000,
            3_600,
            Some(5_000),
        );
        let ours = |state| LightningPayment {
            fee_cap_sats: 0,
            payout: "p".into(),
            to: LightningDestination::Address {
                address: "a@b.c".into(),
                metadata_hash: glass_core::lightning::lnurl_metadata_hash("[]"),
            },
            amount: Value(5),
            network: "signet".into(),
            service: "https://payouts.test".into(),
            request: String::new(),
            refund: String::new(),
            salt: "s".into(),
            intent: None,
            payment: Some(0),
            state,
            reason: None,
        };
        let paid = |preimage| LightningState::Paid {
            invoice: invoice.clone(),
            preimage,
            fee_msat: 1_000,
        };
        let taken = |held: LightningState, theirs: LightningPayment| {
            let mut wallet = Wallet::generate(&mut rand::make_rng::<StdRng>());
            wallet.add_lightning_payment(ours(held));
            let taken = take_over_lightning(&mut wallet, &theirs);
            (taken, wallet.lightning_payments()[0].state.clone())
        };
        use LightningState::{Kept, Lost, Refunded, Refunding, Sending};
        assert_eq!(taken(Sending, ours(paid([7; 32]))), (true, paid([7; 32])));
        assert_eq!(taken(Refunding, ours(Refunded)), (true, Refunded));
        // A preimage that is not the invoice's is no evidence.
        assert_eq!(taken(Sending, ours(paid([6; 32]))), (false, Sending));
        // Never back, nor sideways within a stage, nor over a final state.
        assert_eq!(taken(Refunding, ours(Sending)), (false, Refunding));
        assert_eq!(taken(Lost, ours(Kept)), (false, Lost));
        assert_eq!(taken(Refunded, ours(paid([7; 32]))), (false, Refunded));
        // Another payment's terms, or another service's.
        let salted = LightningPayment {
            salt: "t".into(),
            ..ours(Refunded)
        };
        assert_eq!(taken(Sending, salted), (false, Sending));
        let elsewhere = LightningPayment {
            service: "https://other.test".into(),
            ..ours(Refunded)
        };
        assert_eq!(taken(Sending, elsewhere), (false, Sending));
    }

    /// What the service the test payments were made through said of `id`.
    fn answer(
        id: &str,
        status: Result<Option<lightning::PayoutStatus>, lightning::ClientError>,
    ) -> LightningStatusAnswer {
        LightningStatusAnswer {
            was_refunding: true,
            service: "https://payouts.test".into(),
            id: id.into(),
            status,
        }
    }

    fn service() -> WalletService {
        let network = Network {
            publisher: String::new(),
            vrpc: None,
            archive: None,
            courier: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(1, 1),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let wallet = Wallet::generate_at_with_window(
            &mut rand::make_rng::<StdRng>(),
            network.genesis(),
            network.consensus.uniqueness_window,
        );
        WalletService::new(
            wallet,
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
    }

    /// The [`Mock`] constructors refuse a network whose proofs are MORPS's,
    /// before storage is read or written.
    #[tokio::test]
    async fn the_mock_constructors_refuse_a_morps_network() {
        let mut network = service().network.clone();
        network.consensus = network
            .consensus
            .with_proof_system(ProofSystem::Morps([7; 32]));
        let refused = |r: Result<(), Error>| matches!(r, Err(Error::MissingConfig(_)));
        let storage = || Box::new(MemoryStorage::new());
        let transport = ReqwestTransport::shared;
        let gift = Gift::generate(&service().network);
        assert!(refused(
            WalletService::create(network.clone(), transport(), storage())
                .await
                .map(drop)
        ));
        assert!(refused(
            WalletService::open(network.clone(), transport(), storage())
                .await
                .map(drop)
        ));
        assert!(refused(
            WalletService::restore(network.clone(), transport(), storage(), "words")
                .await
                .map(drop)
        ));
        assert!(refused(
            WalletService::open_gift(network.clone(), transport(), storage(), &gift)
                .await
                .map(drop)
        ));
        assert!(refused(
            WalletService::gift_status(&network, transport(), &gift)
                .await
                .map(drop)
        ));
    }

    #[tokio::test]
    async fn a_lightning_request_must_bind_the_payout_on_this_network_and_courier() {
        let courier = "https://wallet.test/courier";
        let fixture = service();
        let network = Network {
            unbound_for_testing: false,
            publisher_key: Some(fixture.opening().key.0),
            chain: Chain::Main,
            courier: Some(courier.into()),
            ..fixture.network.clone()
        };
        let (mut payee, _) = WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let standing = payee.new_noted_request(None, None).await.unwrap();
        let encoded = standing.encode().unwrap();
        let check = |n: &Network, text: &str| n.parse_lightning_request(text, courier).is_ok();
        assert!(check(&network, &encoded));
        let mut other = network.clone();
        other.chain = Chain::Test;
        assert!(!check(&other, &encoded));
        other = network.clone();
        other.marker = "ab".into();
        assert!(!check(&other, &encoded));
        other = network.clone();
        other.courier = None;
        assert!(!check(&other, &encoded));
        assert!(
            network
                .parse_lightning_request(&encoded, "https://other.test")
                .is_err()
        );
        let mut altered = standing;
        altered.memo = Some("unsigned change".into());
        assert!(!check(&network, &altered.encode().unwrap()));
        let ordinary = payee.new_request(None, None).await.unwrap();
        assert!(!check(&network, &ordinary.encode().unwrap()));
        let priced = payee.new_noted_request(Some(Value(1)), None).await.unwrap();
        assert!(!check(&network, &priced.encode().unwrap()));
        for other in [Some("https://other.test".into()), None] {
            payee.set_courier(other).unwrap();
            let moved = payee.new_noted_request(None, None).await.unwrap();
            assert!(!check(&network, &moved.encode().unwrap()));
        }
    }

    #[tokio::test]
    async fn removing_a_contact_keeps_each_mailbox_at_its_own_couriers() {
        let mut alice = service();
        let mut bob = service();
        let default = "https://default.test";
        let card_courier = "https://card.test";
        let request_courier = "https://request.test";
        alice.set_courier(Some(default.into())).unwrap();
        let bob_card = bob.public_card().await.unwrap();
        let card = alice.wallet.addresses_issued();
        alice.wallet.new_address();
        let request = alice.wallet.addresses_issued();
        alice.wallet.new_address();
        let ask = alice
            .wallet
            .signed_request(
                alice.network.chain,
                request,
                Some(request_courier.into()),
                None,
                None,
            )
            .unwrap();
        let id = alice.wallet.contacts_mut().add(
            "Bob".into(),
            bob_card,
            card,
            false,
            0,
            Some(card_courier.into()),
        );
        let contact = alice.wallet.contacts_mut().get_mut(id).unwrap();
        contact.courier = Some(card_courier.into());
        contact.requests.push(SentRequest {
            index: request,
            request: Card(ask),
            created_at: 0,
            state: RequestState::Cancelled,
            changed_at: 0,
        });

        let routes = |wallet: &WalletService, index| {
            wallet
                .mailboxes(wallet.network.courier.as_deref())
                .into_iter()
                .filter_map(|(courier, mailboxes)| {
                    mailboxes
                        .iter()
                        .any(|(i, _)| *i == index)
                        .then_some(courier)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(routes(&alice, card), [card_courier]);
        assert_eq!(routes(&alice, request), [card_courier, request_courier]);

        alice.remove_contact(id).await.unwrap();
        assert_eq!(routes(&alice, card), [card_courier]);
        assert_eq!(routes(&alice, request), [card_courier, request_courier]);

        alice.set_courier(None).unwrap();
        let unrouted = alice.wallet.addresses_issued();
        alice.wallet.new_address();
        let id = alice.wallet.contacts_mut().add(
            "Bob".into(),
            bob.public_card().await.unwrap(),
            unrouted,
            true,
            0,
            None,
        );
        alice.remove_contact(id).await.unwrap();
        alice.set_courier(Some(default.into())).unwrap();
        assert!(routes(&alice, unrouted).is_empty());
    }

    /// A status answered before one already kept (two scans crossing) never
    /// moves a Lightning payment back.
    #[tokio::test]
    async fn a_stale_payout_status_never_moves_a_payment_back() {
        let mut service = service();
        service.wallet.add_lightning_payment(LightningPayment {
            fee_cap_sats: 0,
            payout: "p".into(),
            to: LightningDestination::Address {
                address: "a@b.c".into(),
                metadata_hash: glass_core::lightning::lnurl_metadata_hash("[]"),
            },
            amount: Value(5),
            network: "signet".into(),
            service: "https://payouts.test".into(),
            request: String::new(),
            refund: String::new(),
            salt: String::new(),
            intent: None,
            payment: Some(0),
            state: LightningState::Refunding,
            reason: Some("no route".into()),
        });
        let status = |state: &str| lightning::PayoutStatus {
            id: "p".into(),
            state: state.into(),
            amount: 5,
            destination: Some(lightning::Destination::Address {
                address: "a@b.c".into(),
                metadata_hash: lightning::Instructions::metadata_hash("[]"),
            }),
            invoice: None,
            preimage: None,
            fee_msat: None,
            reason: None,
            refund: None,
        };
        let payments = service
            .apply_lightning_statuses(vec![answer("p", Ok(Some(status("sending"))))])
            .await
            .unwrap();
        assert_eq!(payments[0].state, LightningState::Refunding);
        let mut stale = answer("p", Ok(Some(status("lost"))));
        stale.was_refunding = false;
        let payments = service.apply_lightning_statuses(vec![stale]).await.unwrap();
        assert_eq!(payments[0].state, LightningState::Refunding);
        assert_eq!(payments[0].reason.as_deref(), Some("no route"));
        let payments = service
            .apply_lightning_statuses(vec![answer("p", Ok(Some(status("refunded"))))])
            .await
            .unwrap();
        assert_eq!(payments[0].state, LightningState::Refunded);
    }

    /// A payment the service reports `lost` (its coin never landed) or
    /// `kept` (it cannot be returned) is recorded as such, with the
    /// service's reason, and is still asked about. Sending, lost and kept
    /// replace one another as the service says; refunding and the final
    /// states never move back to them, but for lost, which replaces
    /// refunding; nothing moves a paid or refunded payment.
    #[tokio::test]
    async fn lost_and_kept_payouts_are_recorded_and_ordered() {
        async fn after(from: LightningState, said: &str) -> (LightningState, Option<String>) {
            let mut service = service();
            service.wallet.add_lightning_payment(LightningPayment {
                fee_cap_sats: 0,
                payout: "p".into(),
                to: LightningDestination::Invoice {
                    invoice: "lntbs1".into(),
                },
                amount: Value(5),
                network: "signet".into(),
                service: "https://payouts.test".into(),
                request: String::new(),
                refund: String::new(),
                salt: String::new(),
                intent: None,
                payment: Some(0),
                state: from,
                reason: None,
            });
            let status = lightning::PayoutStatus {
                id: "p".into(),
                state: said.into(),
                amount: 5,
                destination: None,
                invoice: None,
                preimage: None,
                fee_msat: None,
                reason: Some(format!("{said} reason")),
                refund: None,
            };
            let _ = service
                .apply_lightning_statuses(vec![answer("p", Ok(Some(status)))])
                .await;
            let p = &service.wallet.lightning_payments()[0];
            // Lost and kept are open: the service is asked again.
            assert_eq!(
                !p.state.is_final(),
                service
                    .lightning_status_requests()
                    .iter()
                    .any(|r| r.lookups.iter().any(|l| l.payout == "p")),
                "{:?}",
                p.state
            );
            (p.state.clone(), p.reason.clone())
        }
        use LightningState::*;
        let paid = Paid {
            invoice: "lntbs1".into(),
            preimage: [0; 32],
            fee_msat: 0,
        };
        for (from, said, to) in [
            (Sending, "lost", Lost),
            (Sending, "kept", Kept),
            (Lost, "kept", Kept),
            (Lost, "sending", Sending),
            (Kept, "lost", Lost),
            (Kept, "sending", Sending),
            (Lost, "refunding", Refunding),
            (Kept, "refunded", Refunded),
            (Refunding, "lost", Lost),
            (Refunding, "kept", Refunding),
            (Refunding, "sending", Refunding),
            (Refunded, "lost", Refunded),
            (Refunded, "kept", Refunded),
            (paid.clone(), "lost", paid.clone()),
            (paid.clone(), "sending", paid.clone()),
        ] {
            let moved = from != to;
            let (state, reason) = after(from.clone(), said).await;
            assert_eq!(state, to, "{from:?} told {said}");
            if moved {
                assert_eq!(reason.as_deref(), Some(format!("{said} reason").as_str()));
            }
        }
        // Each is named as the browser and the CLI read it.
        assert_eq!((Lost.name(), Kept.name()), ("lost", "kept"));
        assert!(!Lost.is_final() && !Kept.is_final());
    }

    /// A payment is asked about at the payout service it was made through,
    /// whatever service is configured now, or none, and an answer from
    /// another service is never taken for it.
    #[tokio::test]
    async fn a_payment_is_asked_about_and_answered_only_at_its_own_service() {
        let mut service = service();
        assert_eq!(service.network.withdraw, None);
        for (payout, at) in [
            ("p", "https://a.test"),
            ("q", "https://b.test"),
            ("r", "https://a.test"),
        ] {
            service.wallet.add_lightning_payment(LightningPayment {
                fee_cap_sats: 0,
                payout: payout.into(),
                to: LightningDestination::Address {
                    address: "a@b.c".into(),
                    metadata_hash: glass_core::lightning::lnurl_metadata_hash("[]"),
                },
                amount: Value(5),
                network: "signet".into(),
                service: at.into(),
                request: String::new(),
                refund: String::new(),
                salt: String::new(),
                intent: None,
                payment: Some(0),
                state: LightningState::Sending,
                reason: None,
            });
        }
        let requests: Vec<(String, Vec<String>)> = service
            .lightning_status_requests()
            .into_iter()
            .map(|r| (r.service, r.lookups.into_iter().map(|l| l.payout).collect()))
            .collect();
        assert_eq!(
            requests,
            [
                ("https://a.test".into(), vec!["p".into(), "r".into()]),
                ("https://b.test".into(), vec!["q".into()]),
            ]
        );
        let refunded = |id: &str| lightning::PayoutStatus {
            id: id.into(),
            state: "refunded".into(),
            amount: 5,
            destination: None,
            invoice: None,
            preimage: None,
            fee_msat: None,
            reason: None,
            refund: None,
        };
        // B's word on A's payment is passed over; A's own is kept.
        let payments = service
            .apply_lightning_statuses(vec![
                LightningStatusAnswer {
                    was_refunding: false,
                    service: "https://b.test".into(),
                    id: "p".into(),
                    status: Ok(Some(refunded("p"))),
                },
                LightningStatusAnswer {
                    was_refunding: false,
                    service: "https://a.test".into(),
                    id: "r".into(),
                    status: Ok(Some(refunded("r"))),
                },
            ])
            .await
            .unwrap();
        assert_eq!(
            payments.iter().map(|p| p.state.clone()).collect::<Vec<_>>(),
            [
                LightningState::Sending,
                LightningState::Sending,
                LightningState::Refunded
            ]
        );
    }

    /// The token of a Lightning payment is good again only once its coin
    /// came back unpaid, only for another Lightning payment, and only under
    /// the first one's withdrawal id, however many came back since.
    #[tokio::test]
    async fn a_token_pays_again_only_under_the_withdrawal_that_came_back() {
        let mut service = service();
        let token = vec![7; 146];
        let mut add = |payout: &str| {
            service.wallet.new_address();
            let refund = service
                .request_at(service.wallet.addresses_issued() - 1, None, None)
                .unwrap();
            service.wallet.add_lightning_payment(LightningPayment {
                fee_cap_sats: 0,
                payout: payout.into(),
                to: LightningDestination::Invoice {
                    invoice: "lntbs1".into(),
                },
                amount: Value(5),
                network: "signet".into(),
                service: "https://payouts.test".into(),
                request: String::new(),
                refund: refund.encode().unwrap(),
                salt: String::new(),
                intent: None,
                payment: None,
                state: LightningState::Recorded,
                reason: None,
            });
            hex::encode(refund.opening.address().0)
        };
        let refunds = [add("p"), add("q"), add("r")];
        let wallet = &mut service.wallet;
        assert!(wallet.set_lightning_token("p", token.clone()));
        assert_eq!(wallet.lightning_withdrawal("p"), "p");
        let made = |wallet: &mut Wallet<_>, payout: &str, state| {
            let record = wallet.lightning_payment_mut(payout).unwrap();
            record.payment = Some(0);
            record.state = state;
        };
        use LightningState::*;
        let paid = Paid {
            invoice: "lntbs1".into(),
            preimage: [0; 32],
            fee_msat: 0,
        };
        for state in [Recorded, Sending, Refunding, Lost, Kept, paid.clone()] {
            made(wallet, "p", state.clone());
            assert!(wallet.used_withdrawal_token(&token));
            assert!(!wallet.returned_lightning_token(&token), "{state:?}");
            assert!(wallet.withdrawal_token_taken(&token, None), "{state:?}");
        }
        made(wallet, "p", Refunded);
        // Used, for an on-chain withdrawal, but good for a Lightning payment.
        assert!(wallet.used_withdrawal_token(&token));
        assert!(wallet.returned_lightning_token(&token));

        assert!(wallet.set_lightning_token("q", token.clone()));
        assert_eq!(wallet.lightning_withdrawal("q"), "p");
        assert!(!wallet.returned_lightning_token(&token), "q has it");
        // Another token takes the payment back to its own id, and one never
        // made leaves the token as it was.
        assert!(wallet.set_lightning_token("q", vec![8; 146]));
        assert_eq!(wallet.lightning_withdrawal("q"), "q");
        assert!(wallet.returned_lightning_token(&token));
        assert!(wallet.set_lightning_token("q", token.clone()));

        made(wallet, "q", Refunded);
        assert!(wallet.set_lightning_token("r", token.clone()));
        let record = wallet.lightning_payments()[2].clone();
        let instructions = wallet.lightning_instructions(&record);
        assert_eq!(instructions.withdrawal, "p");
        assert_eq!(instructions.token, Some(hex::encode(&token)));
        let mut dropped = wallet.clone();
        dropped.drop_unpaid_lightning("r");
        assert_eq!(dropped.lightning_withdrawal("r"), "r");
        assert!(dropped.returned_lightning_token(&token));

        // Asked about under the id the service knows, by its own refund
        // address, and settled as itself.
        made(wallet, "r", Sending);
        let lookup = service.lightning_status_requests().remove(0).lookups;
        assert_eq!(lookup.len(), 1);
        assert_eq!(
            (lookup[0].payout.as_str(), lookup[0].withdrawal.as_str()),
            ("r", "p")
        );
        assert_eq!(lookup[0].refund.as_ref(), Some(&refunds[2]));
        let status = |id: &str| lightning::PayoutStatus {
            id: id.into(),
            state: "refunded".into(),
            amount: 5,
            destination: None,
            invoice: None,
            preimage: None,
            fee_msat: None,
            reason: None,
            refund: None,
        };
        assert!(
            service
                .apply_lightning_statuses(vec![answer("r", Ok(Some(status("r"))))])
                .await
                .is_err()
        );
        let payments = service
            .apply_lightning_statuses(vec![answer("r", Ok(Some(status("p"))))])
            .await
            .unwrap();
        assert_eq!(payments[2].state, Refunded);
        assert!(service.wallet.returned_lightning_token(&token));
        // A paid one ends it.
        made(&mut service.wallet, "r", paid);
        assert!(!service.wallet.returned_lightning_token(&token));
    }

    /// A refresh one of whose lookups is answered succeeds beside another
    /// that failed, even when the answer changes nothing; only a refresh
    /// with no lookup answered fails.
    #[tokio::test]
    async fn a_refresh_with_one_answer_succeeds_beside_a_failed_lookup() {
        let mut service = service();
        for payout in ["p", "q"] {
            service.wallet.add_lightning_payment(LightningPayment {
                fee_cap_sats: 0,
                payout: payout.into(),
                to: LightningDestination::Address {
                    address: "a@b.c".into(),
                    metadata_hash: glass_core::lightning::lnurl_metadata_hash("[]"),
                },
                amount: Value(5),
                network: "signet".into(),
                service: "https://payouts.test".into(),
                request: String::new(),
                refund: String::new(),
                salt: String::new(),
                intent: None,
                payment: Some(0),
                state: LightningState::Sending,
                reason: None,
            });
        }
        let sending = lightning::PayoutStatus {
            id: "p".into(),
            state: "sending".into(),
            amount: 5,
            destination: None,
            invoice: None,
            preimage: None,
            fee_msat: None,
            reason: None,
            refund: None,
        };
        let payments = service
            .apply_lightning_statuses(vec![
                answer("p", Ok(Some(sending))),
                answer("q", Err(lightning::ClientError::Malformed)),
            ])
            .await
            .unwrap();
        assert_eq!(
            payments
                .iter()
                .map(|p| (p.payout.as_str(), p.state.clone()))
                .collect::<Vec<_>>(),
            [
                ("p", LightningState::Sending),
                ("q", LightningState::Sending)
            ]
        );
        assert!(
            service
                .apply_lightning_statuses(vec![
                    answer("p", Err(lightning::ClientError::Malformed)),
                    answer("q", Err(lightning::ClientError::Malformed)),
                ])
                .await
                .is_err()
        );
    }

    /// A coin is this wallet's to take when it pays an address the wallet
    /// issued and, if it came through a mailbox, that mailbox's own address:
    /// not the address of another of the wallet's mailboxes, and, handed
    /// over directly, not an address it has yet to issue.
    /// Only a failure after coins were saved made a payment, and only
    /// storage that could not say leaves it unknown; every refusal, a paid
    /// or interrupted intent included, made nothing in that call.
    #[test]
    fn a_payment_failure_says_what_it_made() {
        let after = |cause| Error::PaymentAfterSpend {
            ids: vec![0],
            cause: Box::new(cause),
        };
        assert_eq!(
            after(Error::PublisherBacklogged).payment_outcome(),
            PaymentOutcome::Made
        );
        assert_eq!(
            Error::WithdrawalAfterSpend {
                id: 0,
                key: Digest::default(),
                cause: Box::new(Error::PublisherBacklogged),
            }
            .payment_outcome(),
            PaymentOutcome::Made
        );
        assert_eq!(
            Error::PaymentOutcomeUncertain.payment_outcome(),
            PaymentOutcome::Unknown
        );
        for refusal in [
            Error::IntentPaid {
                intents: vec!["queued".into()],
                ids: vec![0],
            },
            Error::PaymentInterrupted { ids: vec![0] },
            Error::InvalidIntent,
            Error::PublisherBacklogged,
        ] {
            assert_eq!(
                refusal.payment_outcome(),
                PaymentOutcome::NotMade,
                "{refusal}"
            );
        }
    }

    #[tokio::test]
    async fn a_coin_is_taken_only_from_its_addresss_own_mailbox() {
        let mut service = service();
        service.new_address().await.unwrap();
        let first = service.opening_at(0).unwrap();
        let second = service.opening_at(1).unwrap();
        let to = |recipient| glass_core::claim::coin::Coin {
            seed: [1; 32],
            recipient,
            amount: Value(1),
            anchor: StateRoot::empty(),
        };
        assert!(
            service
                .check_payee(&to(first.address()), None, None)
                .is_ok()
        );
        assert!(
            service
                .check_payee(
                    &to(first.address()),
                    Some(At {
                        index: 0,
                        opening: first
                    }),
                    None
                )
                .is_ok()
        );
        assert!(
            service
                .check_payee(
                    &to(first.address()),
                    Some(At {
                        index: 1,
                        opening: second
                    }),
                    None
                )
                .is_err()
        );
        let unissued = service.wallet.opening_at(2);
        assert!(
            service
                .check_payee(&to(unissued.address()), None, None)
                .is_err()
        );
    }

    /// Only a mailbox that takes note-derived coins takes one, and only
    /// under the note that opens it: with none, it waits for one; one
    /// handed over with no mailbox, and no pending handoff of it kept, is
    /// refused.
    #[tokio::test]
    async fn a_note_derived_coin_is_taken_only_at_an_opted_in_mailbox() {
        let mut service = service();
        service.new_address().await.unwrap();
        let first = service.opening_at(0).unwrap();
        let second = service.opening_at(1).unwrap();
        service.wallet.accept_noted_at(1).unwrap();
        let derived = Address::of_note(&service.wallet.identity(), b"note");
        let coin = glass_core::claim::coin::Coin {
            seed: [1; 32],
            recipient: derived,
            amount: Value(1),
            anchor: StateRoot::empty(),
        };
        let wrong = |result: Result<_, Error>| {
            matches!(
                result,
                Err(Error::Wallet(WalletError::Balance(
                    BalanceError::WrongRecipient
                )))
            )
        };
        assert_eq!(
            service
                .check_payee(
                    &coin,
                    Some(At {
                        index: 1,
                        opening: second
                    }),
                    Some(b"note")
                )
                .unwrap(),
            Some((1, b"note".to_vec()))
        );
        assert!(wrong(service.check_payee(
            &coin,
            Some(At {
                index: 0,
                opening: first
            }),
            Some(b"note")
        )));
        assert!(wrong(service.check_payee(
            &coin,
            Some(At {
                index: 1,
                opening: second
            }),
            Some(b"notf")
        )));
        assert!(wrong(service.check_payee(
            &coin,
            Some(At {
                index: 1,
                opening: second
            }),
            None
        )));
        assert!(matches!(
            service.check_payee(
                &coin,
                Some(At {
                    index: 0,
                    opening: first
                }),
                None
            ),
            Err(Error::Wallet(_))
        ));
        assert!(wrong(service.check_payee(&coin, None, Some(b"note"))));
        // The mailbox's own address is still taken as before.
        assert_eq!(
            service
                .check_payee(
                    &glass_core::claim::coin::Coin {
                        recipient: second.address(),
                        ..coin
                    },
                    Some(At {
                        index: 1,
                        opening: second
                    }),
                    Some(b"note")
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn stored_wallet_proof_must_use_the_configured_window() {
        let service = service();
        assert!(service.network.check(&service.wallet).is_ok());

        let wrong = Wallet::generate_at_with_window(
            &mut rand::make_rng::<StdRng>(),
            service.network.genesis(),
            service.network.consensus.uniqueness_window + 1,
        )
        .on_network(service.network.id());
        let loaded = Wallet::from_keyfile(&wrong.to_keyfile()).unwrap();
        assert!(matches!(
            service.network.check(&loaded),
            Err(Error::InvalidProof(_))
        ));
    }

    /// Storage a test can read after a service took it.
    struct Shared(Arc<MemoryStorage>);

    impl Storage for Shared {
        fn load(
            &self,
        ) -> crate::transport::BoxFuture<'_, Result<Option<Vec<u8>>, crate::storage::StorageError>>
        {
            self.0.load()
        }
        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> crate::transport::BoxFuture<'a, Result<(), crate::storage::StorageError>> {
            self.0.save(bytes)
        }
        fn describe(&self) -> String {
            self.0.describe()
        }
    }

    /// Storage a test can read after a service took it, whose next save,
    /// when set, fails without writing.
    struct FailNextSave {
        stored: Arc<MemoryStorage>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Storage for FailNextSave {
        fn load(
            &self,
        ) -> crate::transport::BoxFuture<'_, Result<Option<Vec<u8>>, crate::storage::StorageError>>
        {
            self.stored.load()
        }
        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> crate::transport::BoxFuture<'a, Result<(), crate::storage::StorageError>> {
            if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async {
                    Err(std::io::Error::other("controlled save failure").into())
                });
            }
            self.stored.save(bytes)
        }
        fn describe(&self) -> String {
            self.stored.describe()
        }
    }

    /// Create and gift create refuse, before saving anything, a wallet the
    /// same settings would refuse to reopen; a prover refusing genesis is
    /// an error.
    #[tokio::test]
    async fn a_new_wallet_is_saved_only_under_the_networks_window() {
        let network = service().network.clone();
        let window = network.consensus.uniqueness_window;
        let gift = Gift::generate(&network);
        for prover in [
            Mock {
                uniqueness_window: window + 1,
            },
            Mock {
                uniqueness_window: 0,
            },
        ] {
            let stored = Arc::new(MemoryStorage::new());
            let created = WalletService::create_with_prover(
                network.clone(),
                ReqwestTransport::shared(),
                Box::new(Shared(stored.clone())),
                prover,
            )
            .await;
            assert!(created.is_err());
            assert_eq!(stored.load().await.unwrap(), None);

            let stored = Arc::new(MemoryStorage::new());
            let opened = WalletService::open_gift_with_prover(
                network.clone(),
                ReqwestTransport::shared(),
                Box::new(Shared(stored.clone())),
                &gift,
                prover,
            )
            .await;
            assert!(opened.is_err());
            assert_eq!(stored.load().await.unwrap(), None);
        }
        // The network's own window creates and reopens.
        let stored = Arc::new(MemoryStorage::new());
        let prover = Mock {
            uniqueness_window: window,
        };
        WalletService::create_with_prover(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(Shared(stored.clone())),
            prover,
        )
        .await
        .unwrap();
        WalletService::open_with_prover(
            network,
            ReqwestTransport::shared(),
            Box::new(Shared(stored)),
            prover,
        )
        .await
        .unwrap();
    }

    /// A fresh account restored from a mnemonic on a network with a
    /// non-default window passes the network check only when its proof is
    /// made under that window.
    #[test]
    fn mnemonic_restore_uses_the_networks_window() {
        let mut network = service().network.clone();
        network.consensus = Consensus::new(100, 200);
        assert_ne!(
            network.consensus.uniqueness_window,
            glass_core::parameters::UNIQUENESS_WINDOW
        );
        let mnemonic = bip39::Mnemonic::from_entropy(&[7u8; 16]).unwrap();
        let mut rng = rand::make_rng::<StdRng>();

        let restored = Wallet::from_mnemonic_with_window(
            &mut rng,
            &mnemonic,
            network.genesis(),
            network.consensus.uniqueness_window,
        )
        .on_network(network.id());
        assert!(network.check(&restored).is_ok());

        let default_window =
            Wallet::from_mnemonic(&mut rng, &mnemonic, network.genesis()).on_network(network.id());
        assert_eq!(default_window.address(), restored.address());
        assert!(matches!(
            network.check(&default_window),
            Err(Error::InvalidProof(_))
        ));
    }

    /// Two coins with separate openings under the same prepare proof: the
    /// first Send, of coins with seeds `ids` to `service`'s first address, of
    /// the genesis account of seed `seed`, prepared under the service's
    /// window and its sigil signed at the genesis root.
    fn pending(service: &WalletService, seed: u8, ids: [u8; 2]) -> [PendingCoin; 2] {
        let coins = ids.map(|id| Coin {
            seed: [id; 32],
            recipient: service.wallet.address_at(0),
            amount: Value(1),
            ..Coin::filler()
        });
        let seed = glass_core::resource::id::IDSeed([seed; 32]);
        let window = service.network.consensus.uniqueness_window;
        let publisher = glass_core::testing::test_publisher();
        glass_core::testing::pending_coins(seed, &coins, window, LedgerRef::genesis(), &publisher)
            .try_into()
            .unwrap()
    }

    #[test]
    fn what_receiving_remembers_is_bounded_to_the_newest() {
        let mut seen = ProofsSeen::default();
        let [coin, _] = pending(&service(), 0, [1, 2]);
        for i in 0..=PROOFS_REMEMBERED as u128 {
            seen.verify_succeeded(&glass_core::testing::sigil(i), &coin.coin.prepared);
            seen.verify_failed(hash(Untagged, &[&i.to_le_bytes()]));
        }
        assert_eq!(seen.verified(&glass_core::testing::sigil(0)), None);
        assert!(!seen.failed(&hash(Untagged, &[&0u128.to_le_bytes()])));
        let newest = PROOFS_REMEMBERED as u128;
        assert!(seen.verified(&glass_core::testing::sigil(newest)).is_some());
        assert!(seen.failed(&hash(Untagged, &[&newest.to_le_bytes()])));
        assert_eq!(seen.verified.len(), PROOFS_REMEMBERED);
        assert_eq!(seen.failed.len(), PROOFS_REMEMBERED);
    }

    #[test]
    fn prepared_verification_is_shared_by_coins_with_the_same_statement() {
        let mut service = service();
        let [first, second] = pending(&service, 1, [1, 2]);
        assert!(!service.check_prepared(&first).unwrap());
        service
            .proofs_seen
            .verify_succeeded(&first.sigil, &first.coin.prepared);
        assert!(service.check_prepared(&second).unwrap());

        let mut wrong_opening = second.clone();
        wrong_opening.coin.opening = first.coin.opening;
        assert!(service.check_prepared(&wrong_opening).is_err());
        let mut wrong_anchor = second.clone();
        wrong_anchor.sigil.anchor = 9;
        assert!(service.check_prepared(&wrong_anchor).is_err());
        let mut wrong_window = second.clone();
        wrong_window.coin.prepared.uniqueness_window += 1;
        assert!(service.check_prepared(&wrong_window).is_err());
        // Another statement under the sigil already verified.
        let [mut wrong_root, _] = pending(&service, 1, [1, 3]);
        wrong_root.sigil = second.sigil;
        assert!(service.check_prepared(&wrong_root).is_err());
    }

    #[test]
    fn a_failed_prepared_proof_does_not_block_its_sigil() {
        let mut service = service();
        let [genuine, _] = pending(&service, 2, [3, 4]);
        let mut junk = genuine.clone();
        junk.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([9; 32]);
        assert!(service.check_prepared(&junk).is_err());
        assert!(service.proofs_seen.failed(&hash(
            Untagged,
            &[&glass_core::wire::encode(&junk.coin.prepared)]
        )));
        assert!(service.proofs_seen.verified(&junk.sigil).is_none());
        assert!(service.check_prepared(&junk).is_err());
        assert!(!service.check_prepared(&genuine).unwrap());
    }

    #[tokio::test]
    async fn local_delivery_only_routes_posts_to_the_exact_courier() {
        let (store, url, dir) = courier_at("local-delivery").await;
        let addr = url.strip_prefix("http://").unwrap().parse().unwrap();
        let public = "https://wallet.example/courier";
        let mut wallet = service();
        wallet.set_courier(Some(public.into())).unwrap();
        assert!(
            wallet
                .set_local_delivery(public, "192.0.2.1:9510".parse().unwrap())
                .is_err()
        );
        assert_eq!(
            wallet.delivery_client(public).unwrap().origin(),
            "https://wallet.example"
        );
        wallet.set_local_delivery(public, addr).unwrap();
        assert_eq!(
            wallet.courier_client(public).unwrap().origin(),
            "https://wallet.example"
        );
        assert_eq!(
            wallet
                .delivery_client("https://wallet.example/courier-other")
                .unwrap()
                .origin(),
            "https://wallet.example"
        );
        assert_eq!(
            wallet.request_at(0, None, None).unwrap().courier.as_deref(),
            Some(public)
        );

        let local = wallet.delivery_client(public).unwrap();
        assert_eq!(local.origin(), url);
        let opening = wallet.wallet.opening_at(0);
        local.post(&opening, b"sealed").await.unwrap();
        assert_eq!(store.list(&opening.mailbox(), unix_now()).unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A courier over a store of its own in a fresh directory: the store,
    /// its URL, and the directory to remove.
    async fn courier_at(
        name: &str,
    ) -> (
        Arc<glass_node::courier::CourierStore>,
        String,
        std::path::PathBuf,
    ) {
        use glass_node::courier::{CourierLimits, CourierStore};
        let dir = std::env::temp_dir().join(format!(
            "glass-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let url = glass_node::testing::spawn_courier(store.clone()).await;
        (store, url, dir)
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Bob's first address made his card for a contact, Alice, whose
    /// acceptance he owes: its one variant, under that card and posted at
    /// `courier`, answering `answers`. The contact.
    fn owe_answers(
        bob: &mut WalletService,
        courier: &str,
        answers: Vec<(String, Digest)>,
    ) -> ContactId {
        use crate::contacts::{PendingReply, ReplyVariant};
        use glass_core::parameters::NetworkId;
        use glass_core::resource::id::{IDSeed, MailboxOpening};
        let key = IDSeed([7; 32]).mailbox_key(0);
        let opening = MailboxOpening {
            key: key.derive_pubkey(),
            binding: [7; 32],
        };
        let card = PaymentRequest::new(Chain::Local, NetworkId::unbound(), opening, [7; 16])
            .signed(&key)
            .unwrap();
        let id = bob
            .wallet
            .contacts_mut()
            .add("alice".into(), card, 0, false, 0, None);
        bob.wallet.contacts_mut().owe_reply(
            id,
            PendingReply {
                recipient: opening,
                variants: vec![ReplyVariant {
                    mailbox: 0,
                    envelope: Vec::new(),
                    courier: courier.to_string(),
                    answers,
                    posted: true,
                }],
            },
        );
        id
    }

    /// The entries the acceptance `wallet` owes contact `id` answers.
    fn answered(wallet: &Wallet, id: ContactId) -> Vec<(String, Digest)> {
        let reply = wallet.contacts().get(id).unwrap().reply.as_ref().unwrap();
        reply.variants[0].answers.clone()
    }

    /// The wallet `stored` holds, as a reopen reads it.
    async fn reopened(stored: &MemoryStorage) -> Wallet {
        Wallet::from_keyfile(&stored.load().await.unwrap().unwrap()).unwrap()
    }

    /// An acceptance variant keeps an entry it answers while a pull's
    /// listing of the mailbox at that entry's courier holds it: one the
    /// courier no longer holds (its deletion failed, and it expired since) is
    /// forgotten, and one at a courier whose listing failed is kept. The pull
    /// saves what it forgot, though it takes nothing else, so a reopened
    /// keyfile does not bring it back.
    #[tokio::test]
    async fn an_answered_entry_is_forgotten_once_its_courier_no_longer_lists_it() {
        let (store, url, dir) = courier_at("answered").await;
        let down = "http://127.0.0.1:1".to_string();
        let mut bob = service();
        let stored = Arc::new(MemoryStorage::new());
        bob.storage = Arc::new(Shared(stored.clone()));
        bob.network.courier = Some(url.clone());
        bob.collect_couriers = vec![down.clone()];
        // Bob's first address is his card for Alice, its mailbox holding an
        // entry the courier keeps.
        let held = store
            .post(&bob.wallet.opening_at(0).mailbox(), b"held", unix_now())
            .unwrap()
            .id;
        let answers = |entries: &[(&String, Digest)]| -> Vec<(String, Digest)> {
            entries.iter().map(|&(c, e)| (c.clone(), e)).collect()
        };
        let id = owe_answers(
            &mut bob,
            &url,
            answers(&[(&url, held), (&url, [1; 32]), (&down, [1; 32])]),
        );
        bob.persist().await.unwrap();
        let _ = bob.receive(Origin::Courier).await;
        let kept = answers(&[(&url, held), (&down, [1; 32])]);
        assert_eq!(answered(&bob.wallet, id), kept);
        assert_eq!(answered(&reopened(&stored).await, id), kept);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What a pull forgot and could not save is saved by the next pull,
    /// though that one forgets nothing more: a pull saves whatever memory
    /// holds that storage is not known to, not only what it changed itself,
    /// so a reopened keyfile does not bring the entry back.
    #[tokio::test]
    async fn what_a_pull_forgot_and_could_not_save_is_saved_by_the_next() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (store, url, dir) = courier_at("answered-unsaved").await;
        let mut bob = service();
        let (stored, fail) = (
            Arc::new(MemoryStorage::new()),
            Arc::new(AtomicBool::new(false)),
        );
        bob.storage = Arc::new(FailNextSave {
            stored: stored.clone(),
            fail: fail.clone(),
        });
        bob.network.courier = Some(url.clone());
        let held = store
            .post(&bob.wallet.opening_at(0).mailbox(), b"held", unix_now())
            .unwrap()
            .id;
        let id = owe_answers(
            &mut bob,
            &url,
            vec![(url.clone(), held), (url.clone(), [1; 32])],
        );
        bob.persist().await.unwrap();
        let kept = vec![(url.clone(), held)];
        fail.store(true, SeqCst);
        assert!(bob.receive(Origin::Courier).await.is_err());
        assert_eq!(answered(&bob.wallet, id), kept);
        assert_eq!(answered(&reopened(&stored).await, id).len(), 2);
        bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(answered(&reopened(&stored).await, id), kept);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An entry an acceptance variant answers is forgotten once it is
    /// deleted, which the next pull saves, though its courier is collected
    /// at no more, where no listing would forget it, and though a save
    /// failed in between: a pull saves whatever memory holds that storage is
    /// not known to.
    #[tokio::test]
    async fn an_answered_entry_is_forgotten_once_it_is_deleted() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let (store, url, dir) = courier_at("answered-deleted").await;
        let (_, collected, collected_dir) = courier_at("answered-collected").await;
        let mut bob = service();
        let (stored, fail) = (
            Arc::new(MemoryStorage::new()),
            Arc::new(AtomicBool::new(false)),
        );
        bob.storage = Arc::new(FailNextSave {
            stored: stored.clone(),
            fail: fail.clone(),
        });
        bob.network.courier = Some(collected);
        let held = store
            .post(&bob.wallet.opening_at(0).mailbox(), b"held", unix_now())
            .unwrap()
            .id;
        let id = owe_answers(
            &mut bob,
            &url,
            vec![(url.clone(), held), (url.clone(), [1; 32])],
        );
        bob.persist().await.unwrap();
        fail.store(true, SeqCst);
        assert!(bob.delete_entry(&url, 0, &held).await);
        let kept = vec![(url.clone(), [1; 32])];
        assert_eq!(answered(&bob.wallet, id), kept);
        let _ = bob.receive(Origin::Courier).await;
        bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(answered(&reopened(&stored).await, id), kept);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(collected_dir).unwrap();
    }

    /// A payout service that does not answer holds up neither the other
    /// services' lookups nor its own others: they are out at once, so the
    /// batch takes about one request timeout, not one per stalled lookup.
    #[tokio::test]
    async fn a_stalled_payout_service_does_not_hold_the_others_lookups_up() {
        use crate::transport::{BoxFuture, Response, Transport, TransportError};
        /// Answers `stalled`'s lookups only once each of the healthy
        /// service's has been made; every lookup finds no payout.
        struct Stalling {
            healthy_asked: std::sync::atomic::AtomicUsize,
            healthy: usize,
            released: tokio::sync::Notify,
        }
        impl Transport for Stalling {
            fn request<'a>(
                &'a self,
                _: &'static str,
                url: &'a str,
                _: Option<String>,
                _: Vec<u8>,
                max_body: usize,
            ) -> BoxFuture<'a, Result<Response, TransportError>> {
                self.get(url, max_body)
            }
            fn get<'a>(
                &'a self,
                url: &'a str,
                _: usize,
            ) -> BoxFuture<'a, Result<Response, TransportError>> {
                Box::pin(async move {
                    if url.starts_with("http://stalled.invalid") {
                        // Waits for the healthy service's lookups, then
                        // lets the next stalled one through.
                        self.released.notified().await;
                        self.released.notify_one();
                    } else if self
                        .healthy_asked
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1
                        == self.healthy
                    {
                        self.released.notify_one();
                    }
                    Ok(Response {
                        status: 404,
                        body: Vec::new(),
                        date: None,
                    })
                })
            }
            fn post<'a>(
                &'a self,
                url: &'a str,
                _: &'static str,
                _: Vec<u8>,
                max_body: usize,
            ) -> BoxFuture<'a, Result<Response, TransportError>> {
                self.get(url, max_body)
            }
            fn put<'a>(
                &'a self,
                url: &'a str,
                _: &'static str,
                _: Vec<u8>,
                max_body: usize,
            ) -> BoxFuture<'a, Result<Response, TransportError>> {
                self.get(url, max_body)
            }
        }
        let transport: crate::transport::SharedTransport = Arc::new(Stalling {
            healthy_asked: Default::default(),
            healthy: 2,
            released: tokio::sync::Notify::new(),
        });
        let request = |service: &str, ids: &[&str]| LightningStatusRequest {
            service: service.into(),
            client: PayoutClient::with_transport(service, transport.clone()),
            lookups: ids
                .iter()
                .map(|id| LightningLookup {
                    payout: id.to_string(),
                    withdrawal: id.to_string(),
                    refund: None,
                    was_refunding: false,
                })
                .collect(),
        };
        // The stalled service is asked about first.
        let requests = vec![
            request("http://stalled.invalid", &["s1", "s2"]),
            request("http://healthy.invalid", &["h1", "h2"]),
        ];
        let answers =
            tokio::time::timeout(Duration::from_secs(10), fetch_lightning_statuses(requests))
                .await
                .expect("the healthy service's lookups are made while the stalled one waits");
        let mut asked: Vec<_> = answers
            .iter()
            .map(|answer| {
                assert!(matches!(answer.status, Ok(None)));
                (answer.service.as_str(), answer.id.as_str())
            })
            .collect();
        asked.sort();
        assert_eq!(
            asked,
            [
                ("http://healthy.invalid", "h1"),
                ("http://healthy.invalid", "h2"),
                ("http://stalled.invalid", "s1"),
                ("http://stalled.invalid", "s2"),
            ]
        );
    }
}
