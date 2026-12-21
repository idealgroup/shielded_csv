//! Tipping X handles through a names service ([`crate::names`]): the sender's
//! side — look a handle up, pay its wallet or escrow the tip, see where each
//! escrowed tip stands, take one back — and the recipient's — register the
//! wallet's name, keep its bundles topped up, list and claim the tips
//! waiting for it, and fetch each claim's payout from the service. Also
//! [`WalletService::sweep_credited`] and [`WalletService::key_spent`], which
//! the names service runs on the escrow accounts it holds.
//!
//! An escrow account is a gift account ([`Gift`]) whose secret the sender
//! derives from its own seed, the handle and an epoch
//! ([`Wallet::escrow_secret`]). Every tip into escrow pays an account of its
//! own, once: the sender keeps the tip's coin proof from the ratchet that
//! finalised it and hands the service the secret with that proof, which the
//! service credits to its own copy of the account before it says it holds
//! it. Either side can then sweep the account's one coin. The first sweep to
//! land wins; the other copy then finds the account's key spent and reports
//! [`Error::AlreadySwept`].

use super::*;
use crate::names::{self, Lookup, NamesClient, Signed};
use crate::wallet::{PENDING_PREVIOUS_CHARS, PendingUpload};
use crate::{Escrow, EscrowState, PAYEE_REQUEST_BYTES, PAYEE_USER_ID_BYTES, TipPayee};
use glass_core::claim::coin::CoinId;
use glass_core::relations::AccountProver;

use crate::transport::MaybeSendSync;
use glass_core::resource::id::PublicKey;

/// Seconds in a day.
const DAY: u64 = 86_400;

/// How many times one take-back runs its escrow account where a backup
/// courier is configured: once to hold the sweep signed or resumed, once to
/// send it, once more to send a replacement signed when its anchor went
/// stale, and once to spare.
const TAKE_BACK_ROUNDS: usize = 4;

/// The maximum number of recipients in one confirmed tip batch.
pub const MAX_TIP_RECIPIENTS: usize = 25;

/// How a tip reached its handle ([`WalletService::tip`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TipRoute {
    /// The handle has a wallet: paid to one of its bundles.
    Registered {
        user_id: String,
        /// The name key the bundle was signed by.
        key: PublicKey,
        address: Address,
        /// Retained for compatibility. New tips always report false.
        last_resort: bool,
    },
    /// The handle has none, or none of its wallet's addresses was left for
    /// this wallet (`exhausted`, [`Resolved::Exhausted`]): paid to an escrow
    /// account of this wallet's, opened for this tip, at `address`. The
    /// names service is not handed
    /// the account by [`WalletService::tip`]: the caller asks
    /// [`WalletService::hand_over_tip`] once the tip returns, and
    /// [`WalletService::refresh_tips`] hands over every final tip not
    /// handed over yet. Until then the tip is listed
    /// [`TipStatus::Landing`].
    Escrow {
        address: Address,
        epoch: u32,
        exhausted: bool,
    },
}

/// The route a user confirmed for a tip before it is paid
/// ([`WalletService::tip`]): what [`WalletService::resolve_handle`] showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmedRoute {
    /// The handle had no wallet, or none of its wallet's addresses was
    /// free for this wallet: the tip goes into escrow, and can be taken
    /// back.
    Escrow,
    /// The handle's wallet, paid at this address of its kept bundle.
    Registered { address: Address },
    /// The handle's wallet, the X account `user_id` under the name key
    /// `key`, of which this wallet kept no bundle when it was shown
    /// ([`Resolved::Named`]): the tip takes one of that account's bundles.
    Account { user_id: String, key: PublicKey },
}

/// Who a handle names ([`WalletService::resolve_handle`], or
/// [`WalletService::take_handle`] as a tip is paid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// The handle has a wallet, paid at `payee`'s bundle, which this wallet
    /// keeps for the handle.
    Registered {
        payee: TipPayee,
        /// The bundle, parsed and checked against the name key.
        request: Box<PaymentRequest>,
        key: PublicKey,
        /// Whether the bundle was kept before this call: no bundle was
        /// taken from the service for it. Always so from
        /// [`WalletService::resolve_handle`], which takes none.
        kept: bool,
        /// The account's display name, as the service holds it with the
        /// binding ([`names::Registered::name`]): bound to `payee`'s X id,
        /// not to the handle, so it names whom the bundle pays, as X named
        /// them when they signed in. May be empty.
        name: String,
    },
    /// The handle has a wallet, the X account `user_id` under the name key
    /// `key` (as `POST /names/key` names it), of which this wallet keeps no
    /// bundle yet: a tip takes one ([`WalletService::take_handle`]) once
    /// it is confirmed ([`ConfirmedRoute::Account`]). `name` as for
    /// [`Self::Registered`].
    Named {
        handle: String,
        user_id: String,
        key: PublicKey,
        name: String,
    },
    /// No wallet has registered the handle: a tip goes into escrow.
    NotRegistered { handle: String },
    /// A wallet has registered the handle, but the names service has no
    /// address of it left for this wallet: every bundle it uploaded is
    /// taken, and this wallet keeps none for the handle (or keeps only a
    /// legacy shared one, which is not paid). A tip goes into escrow, as
    /// for [`Self::NotRegistered`], which the handle's wallet claims by its
    /// name key. Nothing is kept for the handle. Found only by taking a
    /// bundle ([`WalletService::take_handle`]); for [`EXHAUSTED_FOR_SECS`]
    /// after, while `/key` still names the same account and key, this
    /// wallet then resolves the handle so without taking a bundle
    /// ([`WalletService::resolve_handle`]).
    Exhausted { handle: String },
}

/// How long, in seconds, a handle whose bundles a take found used up for
/// this wallet resolves to [`Resolved::Exhausted`] without a take
/// ([`WalletService::resolve_handle`]): long enough for the tip refused
/// with [`Error::TipRouteChanged`] to be confirmed again for escrow, short
/// enough that a sender is soon shown the wallet again once its owner
/// refills it.
pub const EXHAUSTED_FOR_SECS: u64 = 60;

/// A handle whose bundles a take found used up for this wallet: the
/// account and name key `/key` named then, and when (the service's clock,
/// in seconds).
pub(crate) struct ExhaustedHandle {
    user_id: String,
    key: PublicKey,
    at: u64,
}

/// How far `/key` resolves a handle ([`WalletService::named_route`]).
enum Named {
    Resolved(Box<Resolved>),
    /// A registered account this wallet keeps no bundle of; `shared`, the
    /// legacy shared address it keeps for the handle, if any.
    Account {
        handle: String,
        user_id: String,
        key: PublicKey,
        name: String,
        shared: Option<Address>,
    },
}

impl Resolved {
    /// Whether a tip to this resolution goes into escrow
    /// ([`ConfirmedRoute::Escrow`]).
    pub fn escrowed(&self) -> bool {
        matches!(self, Self::NotRegistered { .. } | Self::Exhausted { .. })
    }
}

/// A tip made ([`WalletService::tip`]).
#[derive(Debug)]
pub struct Tipped {
    pub handle: String,
    pub route: TipRoute,
    pub paid: Paid,
}

/// Where an escrowed tip stands, as this wallet knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipStatus {
    /// Paid into its escrow account, which the names service does not hold
    /// yet: the tip is not final, or the service has not acknowledged it.
    /// Only this wallet can move it.
    Landing,
    /// Held by the names service, waiting for the handle's wallet to claim
    /// it.
    Waiting,
    /// Its escrow account's key spent by a sweep this wallet did not sign,
    /// or one that beat its own take-back: the handle's claim, or another
    /// copy of this wallet taking it back. This wallet cannot tell which
    /// ([`EscrowState::Spent`], [`EscrowState::TakeBackLost`]).
    Spent,
    /// Taken back by this wallet, asked to.
    TakenBack,
    /// Taken back by this wallet because it was past its expiry.
    Refunded,
}

/// An escrowed tip ([`WalletService::tips`]): a sent payment to an escrow
/// account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tip {
    /// The payment's history id.
    pub payment: u64,
    pub handle: String,
    pub escrow: Address,
    pub amount: Value,
    pub timestamp: Option<u64>,
    /// When this wallet takes it back by itself, if it is still landing or
    /// waiting.
    pub expires_at: Option<u64>,
    pub status: TipStatus,
    /// For a tip still landing or waiting, the origin of the names service
    /// it was escrowed with when that is not the one configured now: a
    /// landing tip is not handed over while it is not
    /// ([`TipChange::OtherService`]), and can still be taken back.
    pub other_service: Option<String>,
}

/// A take-back ([`WalletService::take_back`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenBack {
    pub handle: String,
    pub escrow: Address,
    /// What the sweep paid back to this wallet.
    pub amount: Value,
    /// Whether the sweep's coin is credited in this wallet. Until it is, the
    /// escrow record keeps the escrow account's keyfile, which proves it,
    /// and [`WalletService::refresh_tips`] finishes it from there.
    pub credited: bool,
    pub expired: bool,
}

/// What [`WalletService::refresh_tips`] did to one escrow account.
#[derive(Debug)]
pub enum TipChange {
    /// Its secret reached the service.
    Uploaded { handle: String, escrow: Address },
    /// Its escrow account's key was found spent by a sweep this wallet did
    /// not sign, or one that beat its own take-back ([`TipStatus::Spent`]).
    Spent { handle: String, escrow: Address },
    /// Taken back, past its expiry or finishing an earlier take-back (its
    /// refund credited, or not yet: [`TakenBack::credited`]).
    TakenBack(TakenBack),
    /// Its tip is final but was escrowed with another names service than
    /// the one configured now (`escrowed`, that service's origin): nothing
    /// was sent, and its escrow stays as it is, landing, for this wallet
    /// to take back or to hand over once that service is configured again
    /// ([`Error::NamesServiceChanged`]).
    OtherService {
        handle: String,
        escrow: Address,
        escrowed: String,
    },
    /// Something failed; tried again on the next refresh.
    Failed {
        handle: String,
        escrow: Address,
        error: Error,
    },
}

/// What a tip's payment records with its coin ([`WalletService::pay_inner`]).
#[derive(Debug, Clone)]
pub(crate) struct Tipping<'a, P: AccountProver = Mock> {
    /// The handle the payment tips ([`crate::Transfer::tip`]).
    pub handle: &'a str,
    /// For a tip list's payment, the list it belongs to.
    pub batch: Option<crate::history::TipBatch>,
    /// For a tip into escrow, the record of the account it opens, saved
    /// with the tip's coin in the save that makes the payment: a payment
    /// refused or unmade leaves no record, and a paid escrow's record is
    /// saved no later than its coin.
    pub escrow: Option<Box<Escrow<P>>>,
}

impl<P: AccountProver> Tipping<'_, P> {
    /// Record the escrow the tip opens; false when the record finds no room
    /// ([`crate::ESCROWS_KEPT`]), which the tip checked before paying.
    pub(crate) fn apply(&self, wallet: &mut Wallet<P>) -> bool {
        match &self.escrow {
            None => true,
            Some(escrow) => {
                wallet.escrows().iter().any(|e| e.address == escrow.address)
                    || wallet.add_escrow((**escrow).clone())
            }
        }
    }
}

/// One waiting tip claimed ([`WalletService::claim_tips`]).
#[derive(Debug)]
pub struct ClaimAttempt {
    /// The escrow account, hex, as the service lists it.
    pub escrow: String,
    /// The tip as listed.
    pub amount: Value,
    /// The address of the request the sweep was asked to pay: a fresh one,
    /// saved before the claim was sent, or the one a claim the same call
    /// made before was refused outright on. The received payment that
    /// brings the tip in pays it.
    pub address: Address,
    /// The sweep's coin, when the service's answer carried its handoff:
    /// what tells, by [`crate::Wallet::has_received`], that the payout is
    /// in, whichever copy or tab of this wallet credited it.
    pub coin: Option<CoinId>,
    /// What the service did: swept, or why not. Whatever it says, or if
    /// nothing comes back, a sweep the claim made is listed with its
    /// payout until this wallet has credited it ([`WalletService::collect_payouts`]).
    pub result: Result<names::Claimed, Error>,
}

/// What [`WalletService::recover_issued`] took up.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recovered {
    /// Whether it moved the addresses issued (and saved that).
    pub moved: bool,
    /// The couriers this wallet's uploads named, newest first, each read
    /// from a bundle its own name key signed: where tips to the addresses
    /// it took up were delivered.
    pub couriers: Vec<String>,
}

/// A claim's payout, as [`WalletService::collect_payouts`] found it.
#[derive(Debug)]
pub struct Payout {
    /// The escrow account, hex, as the service lists it.
    pub escrow: String,
    /// The handle the tip was claimed under.
    pub handle: String,
    /// The address the sweep pays, if the service's word for it parses.
    pub address: Option<Address>,
    /// The sweep's coin, if the service's word for it parses: once the
    /// service lists the payout no more (acknowledged, by any copy or tab
    /// of this wallet), [`crate::Wallet::has_received`] on it still tells
    /// whether it is in.
    pub coin: Option<CoinId>,
    pub amount: Value,
    pub state: PayoutState,
}

/// Where a payout stands in this wallet.
#[derive(Debug)]
pub enum PayoutState {
    /// Credited in this wallet. `acknowledged` once the service confirmed
    /// it was told so (`received` answered): the payout is settled and no
    /// longer listed. Until then the service still lists it, and counts
    /// its escrow against its limits: it is acknowledged again by the next
    /// collection, which a caller keeps running for its handle (or by key,
    /// [`WalletService::collect_owed`]) until it is. `awaiting_backup` when
    /// the service was not told because the wallet holding the credit is
    /// not saved or not uploaded to the backup courier yet
    /// ([`WalletService::back_up`] failed): a restore from the backup there
    /// finds the payout still listed, and the next collection uploads the
    /// backup and tells the service.
    Credited {
        acknowledged: bool,
        awaiting_backup: bool,
    },
    /// Not credited yet: its sigil has not landed, or the service has no
    /// handoff for it yet. Fetched again next time.
    Arriving,
    /// Its handoff did not credit; tried again next time.
    Failed(Error),
}

/// What [`WalletService::claim_tips`] did: the payouts of earlier claims it
/// collected first, then a claim of each tip waiting.
#[derive(Debug, Default)]
pub struct Claims {
    pub payouts: Vec<Payout>,
    pub attempts: Vec<ClaimAttempt>,
}

// The escrow account's storage writes into the owning wallet, shared with
// the account's service.
impl<P: AccountProver + 'static> WalletService<P>
where
    Wallet<P>: MaybeSendSync,
{
    fn names_client(&self) -> Result<NamesClient, Error> {
        let url = self.network.names.clone().ok_or(Error::MissingConfig(
            "no names service is configured ([wallet] names, or [names] beside [faucet])",
        ))?;
        Ok(NamesClient::with_transport(
            url,
            self.network.id(),
            self.transport.clone(),
        ))
    }

    /// The origin of the names service configured now
    /// ([`names::service_origin`]): what an escrow or a pending upload must
    /// have been made for to be sent to it, and a sign-in's code issued by
    /// to be registered with it.
    pub fn names_origin(&self) -> Option<String> {
        self.network
            .names
            .as_deref()
            .and_then(names::service_origin)
    }

    /// [`Self::names_origin`] as a keyfile keeps it with what is saved for
    /// the service (an escrow, a pending upload): within the bound the
    /// keyfile is checked against on every load
    /// ([`crate::wallet::NAMES_ORIGIN_CHARS`]), so that nothing is saved
    /// that the wallet would then refuse to open. Checked before anything
    /// is paid, issued or saved.
    fn kept_names_origin(&self) -> Result<String, Error> {
        let origin = self.names_origin().ok_or(Error::MissingConfig(
            "the names service is not at an http(s) URL",
        ))?;
        if origin.len() > crate::wallet::NAMES_ORIGIN_CHARS {
            return Err(Error::MissingConfig(
                "the names service's origin is longer than a keyfile keeps (256 bytes)",
            ));
        }
        Ok(origin)
    }

    fn handle(handle: &str) -> Result<String, Error> {
        names::normalise_handle(handle).ok_or(Error::BadHandle)
    }

    fn clock_now(&self) -> Result<u64, Error> {
        self.now().ok_or(Error::MissingConfig(
            "a clock is required to sign a names call: set_clock",
        ))
    }

    /// The names service's courier, expiry and limits.
    pub async fn names_status(&self) -> Result<names::Status, Error> {
        Ok(self.names_client()?.status().await?)
    }

    /// Look `handle` up at the names service. A registered handle's answer
    /// carries one of its wallet's bundles, which the service hands no one
    /// else: look up only to pay. [`Self::resolve_handle`] keeps the bundle,
    /// as a tip does.
    pub async fn lookup_handle(&self, handle: &str) -> Result<Lookup, Error> {
        let handle = Self::handle(handle)?;
        Ok(self.names_client()?.lookup(&handle).await?)
    }

    /// Who `handle` names, for showing before a tip: taking no bundle. A
    /// registered handle is asked of the service by `POST /names/key`. One
    /// this wallet keeps a bundle for ([`TipPayee`]) is checked to name the
    /// same account and key, and resolves to that bundle
    /// ([`Resolved::Registered`], `kept`); one it keeps none for (or only a
    /// legacy shared one, which is never paid) resolves to the account the
    /// service names ([`Resolved::Named`]), whose bundle a tip takes once
    /// confirmed ([`Self::take_handle`]), or, if a take found that very
    /// account's bundles under that very key used up for this wallet less
    /// than [`EXHAUSTED_FOR_SECS`] ago, to the escrow route
    /// ([`Resolved::Exhausted`]). Past that, or once `/key` names another
    /// account or key, or with no clock set, what the take found is dropped
    /// and the account is shown again. If a kept bundle's binding changed (another
    /// account or key, or the handle unregistered), the kept bundle stays and
    /// the call fails with [`Error::NameKeyChanged`]; the caller decides
    /// whether to [`Self::forget_handle`] and resolve afresh.
    pub async fn resolve_handle(&mut self, handle: &str) -> Result<Resolved, Error> {
        let handle = Self::handle(handle)?;
        let client = self.names_client()?;
        self.save_settled().await?;
        let kept = self.wallet.payee(&handle).cloned();
        let named = client.key(&handle).await?;
        match self.named_route(handle, kept, named)? {
            Named::Resolved(resolved) => Ok(*resolved),
            Named::Account {
                handle,
                user_id,
                key,
                name,
                ..
            } => {
                if self.still_exhausted(&handle, &user_id, &key) {
                    return Ok(Resolved::Exhausted { handle });
                }
                Ok(Resolved::Named {
                    handle,
                    user_id,
                    key,
                    name,
                })
            }
        }
    }

    /// Whether a take found `handle`'s bundles used up for this wallet
    /// under the account `user_id` and key `key` less than
    /// [`EXHAUSTED_FOR_SECS`] ago. An entry that no longer answers so (too
    /// old, another binding, or no clock to tell its age) is dropped.
    fn still_exhausted(&mut self, handle: &str, user_id: &str, key: &PublicKey) -> bool {
        let now = self.now();
        let Some(entry) = self.handles_exhausted.get(handle) else {
            return false;
        };
        let fresh = now.is_some_and(|now| now.saturating_sub(entry.at) < EXHAUSTED_FOR_SECS);
        if fresh && entry.user_id == user_id && entry.key == *key {
            return true;
        }
        self.handles_exhausted.remove(handle);
        false
    }

    /// Remember that a take found `handle`'s bundles used up for this
    /// wallet under the account `user_id` and key `key`. Not remembered
    /// with no clock set: its age could not be told.
    fn mark_exhausted(&mut self, handle: &str, user_id: &str, key: PublicKey) {
        if let Some(at) = self.now() {
            self.handles_exhausted.insert(
                handle.to_owned(),
                ExhaustedHandle {
                    user_id: user_id.to_owned(),
                    key,
                    at,
                },
            );
        }
    }

    /// What `/key`'s answer `named` says of `handle`, with `kept` the
    /// bundle this wallet keeps for it: resolved as far as it goes without
    /// taking a bundle.
    fn named_route(
        &self,
        handle: String,
        kept: Option<TipPayee>,
        named: Option<names::NameKey>,
    ) -> Result<Named, Error> {
        let Some(named) = named else {
            return match kept {
                Some(_) => Err(Error::NameKeyChanged { handle }),
                None => Ok(Named::Resolved(Box::new(Resolved::NotRegistered {
                    handle,
                }))),
            };
        };
        let key = names::parse_key(&named.key);
        if let Some(payee) = &kept {
            if named.user_id != payee.user_id
                || key.is_none()
                || key != names::parse_key(&payee.key)
            {
                return Err(Error::NameKeyChanged { handle });
            }
            if !payee.last_resort {
                let (request, key) = self.check_bundle(&payee.key, &payee.request)?;
                return Ok(Named::Resolved(Box::new(Resolved::Registered {
                    payee: payee.clone(),
                    request: Box::new(request),
                    key,
                    kept: true,
                    name: names::display_name(&named.name),
                })));
            }
        }
        let key = key.ok_or(Error::BadNameRequest("the name key is not an x-only key"))?;
        if !crate::wallet::is_x_id(&named.user_id) {
            return Err(Error::BadNameRequest("the account's X id is not a number"));
        }
        // A legacy shared bundle kept for the handle: never paid, so its
        // address is what a replacement must differ from.
        let shared = match &kept {
            Some(payee) => Some(
                self.check_bundle(&payee.key, &payee.request)?
                    .0
                    .opening
                    .address(),
            ),
            None => None,
        };
        Ok(Named::Account {
            handle,
            user_id: named.user_id,
            key,
            name: names::display_name(&named.name),
            shared,
        })
    }

    /// Who `handle` names, for paying it: what [`Self::resolve_handle`]
    /// shows, except that a registered handle this wallet keeps no bundle
    /// for (or only a legacy shared one) is looked up, taking one bundle,
    /// which is checked (signed by the name key the service named, naming
    /// a courier, within what a keyfile keeps) and kept, saved, as this
    /// wallet's standing address for the handle ([`Resolved::Registered`],
    /// not `kept`). What [`Self::tip`] and [`Self::tip_many`] run once the
    /// user confirmed `confirmed`, if anything was shown: for
    /// [`ConfirmedRoute::Account`], a handle that names another account or
    /// key by then fails with [`Error::TipRouteChanged`] before any bundle
    /// is taken, and a bundle the lookup hands for another one is not kept.
    /// A bundle taken stays kept whatever becomes of the tip. With none
    /// left for this wallet (`503 exhausted`, or only the legacy shared
    /// address) the handle resolves to [`Resolved::Exhausted`], and so
    /// does every [`Self::resolve_handle`] for [`EXHAUSTED_FOR_SECS`] after
    /// while `/key` names the same account and key, or until a take finds
    /// a bundle again; a legacy shared bundle kept stays kept. A take
    /// always asks `/lookup`, whatever was found before.
    pub async fn take_handle(
        &mut self,
        handle: &str,
        confirmed: Option<&ConfirmedRoute>,
    ) -> Result<Resolved, Error> {
        let handle = Self::handle(handle)?;
        let client = self.names_client()?;
        self.save_settled().await?;
        let kept = self.wallet.payee(&handle).cloned();
        let named = client.key(&handle).await?;
        let (handle, user_id, key, shared) = match self.named_route(handle, kept.clone(), named)? {
            Named::Resolved(resolved) => return Ok(*resolved),
            Named::Account {
                handle,
                user_id,
                key,
                shared,
                ..
            } => (handle, user_id, key, shared),
        };
        let shown_other = |id: &str, k: &PublicKey| {
            matches!(confirmed, Some(ConfirmedRoute::Account { user_id, key })
                if user_id != id || key != k)
        };
        if shown_other(&user_id, &key) {
            return Err(Error::TipRouteChanged { handle });
        }
        let registered = match client.lookup(&handle).await {
            Err(names::ClientError::Exhausted) => {
                self.mark_exhausted(&handle, &user_id, key);
                return Ok(Resolved::Exhausted { handle });
            }
            Ok(Lookup::NotRegistered) if kept.is_some() => {
                return Err(Error::NameKeyChanged { handle });
            }
            Ok(Lookup::NotRegistered) => return Ok(Resolved::NotRegistered { handle }),
            Ok(Lookup::Registered(registered)) => registered,
            Err(e) => return Err(e.into()),
        };
        // The binding can change between /key and /lookup.
        let looked_up = names::parse_key(&registered.key);
        if registered.user_id != user_id || looked_up != Some(key) {
            if kept.is_some() {
                return Err(Error::NameKeyChanged { handle });
            }
            if confirmed.is_some() {
                return Err(Error::TipRouteChanged { handle });
            }
        }
        let (request, key) = self.check_bundle(&registered.key, &registered.request)?;
        if shared == Some(request.opening.address()) {
            self.mark_exhausted(&handle, &user_id, key);
            return Ok(Resolved::Exhausted { handle });
        }
        if registered.request.len() > PAYEE_REQUEST_BYTES
            || registered.user_id.len() > PAYEE_USER_ID_BYTES
        {
            return Err(Error::BadNameRequest("the bundle is too long to keep"));
        }
        if !crate::wallet::is_x_id(&registered.user_id) {
            return Err(Error::BadNameRequest("the account's X id is not a number"));
        }
        let name = names::display_name(&registered.name);
        let payee = TipPayee {
            handle,
            user_id: registered.user_id,
            key: hex::encode(key.to_bytes()),
            request: registered.request,
            last_resort: false,
        };
        self.handles_exhausted.remove(&payee.handle);
        // The bundle is this wallet's from here on, whether or not it is
        // saved: the service hands it to no one else. Not saved, it stays
        // kept and unsaved, and the next call saves it before it reports
        // anything (`save_settled`).
        self.wallet.keep_payee(payee.clone());
        self.persist().await?;
        Ok(Resolved::Registered {
            payee,
            request: Box::new(request),
            key,
            kept: false,
            name,
        })
    }

    /// Drop the bundle kept for `handle`, so that the next
    /// [`Self::resolve_handle`] or [`Self::tip`] looks it up afresh: what a
    /// caller does once it accepts [`Error::NameKeyChanged`]. Also forgets
    /// that a take found the handle's bundles used up
    /// ([`Resolved::Exhausted`]). Whether a bundle was kept.
    pub async fn forget_handle(&mut self, handle: &str) -> Result<bool, Error> {
        let handle = Self::handle(handle)?;
        self.handles_exhausted.remove(&handle);
        self.save_settled().await?;
        let before = self.wallet.clone();
        if !self.wallet.forget_payee(&handle) {
            return Ok(false);
        }
        self.persist_or_restore(before).await?;
        Ok(true)
    }

    /// The payment request of the bundle `request`, parsed for this network
    /// and checked: the bundle signed by the name key `key` (hex), the
    /// request by the key of its address, and naming a courier.
    fn check_bundle(&self, key: &str, request: &str) -> Result<(PaymentRequest, PublicKey), Error> {
        let key = names::parse_key(key)
            .ok_or(Error::BadNameRequest("the name key is not an x-only key"))?;
        let request = names::open_bundle(&key, &self.network.id(), request).ok_or(
            Error::BadNameRequest("the bundle is not signed by the handle's name key"),
        )?;
        let request = self.parse_request(request)?;
        if request.courier.is_none() {
            return Err(Error::BadNameRequest("the bundle names no courier"));
        }
        if request.amount.is_some() {
            return Err(Error::BadNameRequest("the bundle names an amount"));
        }
        Ok((request, key))
    }

    /// A tip's payment to `to`: anonymous, as every tip is (the payee is
    /// never told who tipped), and carrying no card of this wallet's,
    /// whatever its sharing setting: an escrow account is no contact, as a
    /// gift is not, and a handle's wallet learns nothing of the sender.
    fn tip_recipient(to: PaymentRequest, amount: Value) -> Recipient {
        Recipient {
            to,
            amount: Some(amount),
            destination: None,
            tell_sender: false,
            intent: None,
            attach_card: Some(false),
            expect: None,
            require_unpaid: false,
            listed: None,
            note: None,
        }
    }

    /// Tip `amount` to the X account `handle`: to its wallet when one has
    /// registered the handle at the names service (the bundle
    /// it keeps, or takes now ([`Self::take_handle`]), signed by the name key the
    /// service named), else (no wallet registered, or none of its bundles
    /// left for this wallet: [`Resolved::Exhausted`]) into an escrow account
    /// of this wallet's opened for this tip alone, which goes to the service
    /// once the tip is final so that the handle's wallet can claim it. Paid as [`Self::pay`] does
    /// for `timeout`, the payment recording the handle it tipped
    /// ([`crate::Transfer::tip`]). An escrow's record is saved with the
    /// tip's coin, in the save that makes the payment: a tip whose payment
    /// fails after it was made is still listed and can be taken back, and
    /// one refused or unmade leaves no record. The proof is kept at the
    /// ratchet that finalises the tip.
    ///
    /// The call returns as soon as the payment does, handing the service
    /// nothing: the payment's attempt record is dropped as it returns, and
    /// nothing may be awaited after that, so that a tip stopped part-way is
    /// either named to the next payment (its record kept) or already
    /// reported. The account goes to the service, with the tip's coin
    /// proof, by [`Self::hand_over_tip`], which a caller runs once this
    /// returns, or by [`Self::refresh_tips`] once the tip is final.
    ///
    /// A caller that showed the user where the tip goes passes what it
    /// showed as `confirmed`: if the handle resolves anywhere else now (it
    /// registered a wallet in between, say, so that the tip would no longer
    /// be escrowed and revocable, or a named account's bundles ran out for
    /// this wallet), nothing is paid and the call fails with
    /// [`Error::TipRouteChanged`], for the caller to ask again. A bundle
    /// taken for the tip stays kept however the tip ends.
    ///
    /// A bundle is taken only once the tip is known to be payable as far
    /// as can be told without one: the balance covers `amount`
    /// ([`BalanceError::InsufficientBalance`]) and, for a tip confirmed
    /// into escrow, an escrow can be opened ([`Error::EscrowsFull`], or the
    /// names service's origin too long to keep). The payment checks again.
    pub async fn tip<S, F>(
        &mut self,
        handle: &str,
        amount: Value,
        confirmed: Option<ConfirmedRoute>,
        timeout: Duration,
        sleep: S,
    ) -> Result<Tipped, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let handle = Self::handle(handle)?;
        let client = self.names_client()?;
        // Checked before a bundle is taken, on the wallet as settled: the
        // payment's own checks follow.
        self.save_settled().await?;
        if amount > self.wallet.balance() {
            return Err(Error::Balance(BalanceError::InsufficientBalance));
        }
        if confirmed == Some(ConfirmedRoute::Escrow) {
            if !self.wallet.can_add_escrow() {
                return Err(Error::EscrowsFull);
            }
            self.kept_names_origin()?;
        }
        let resolved = self.take_handle(&handle, confirmed.as_ref()).await?;
        if let Some(confirmed) = &confirmed {
            Self::check_tip_route(&handle, &resolved, confirmed)?;
        }
        match resolved {
            // `take_handle` takes a named account's bundle, or fails.
            Resolved::Named { handle, .. } => Err(Error::TipRouteChanged { handle }),
            Resolved::Registered {
                payee,
                request,
                key,
                ..
            } => {
                let address = request.opening.address();
                let paid = self
                    .pay_inner(
                        vec![Self::tip_recipient(*request, amount)],
                        timeout,
                        sleep,
                        true,
                        Some(&[Tipping {
                            handle: &handle,
                            batch: None,
                            escrow: None,
                        }]),
                    )
                    .await?;
                Ok(Tipped {
                    handle,
                    route: TipRoute::Registered {
                        user_id: payee.user_id,
                        key,
                        address,
                        last_resort: payee.last_resort,
                    },
                    paid,
                })
            }
            resolved @ (Resolved::NotRegistered { .. } | Resolved::Exhausted { .. }) => {
                let exhausted = matches!(resolved, Resolved::Exhausted { .. });
                let status = client.status().await?;
                if !self.wallet.can_add_escrow() {
                    return Err(Error::EscrowsFull);
                }
                let escrow = self.new_escrow(&handle, &status, self.wallet.next_escrow_epoch())?;
                let request = self.escrow_request(&escrow)?;
                let paid = self
                    .pay_inner(
                        vec![Self::tip_recipient(request, amount)],
                        timeout,
                        sleep,
                        true,
                        Some(&[Tipping {
                            handle: &handle,
                            batch: None,
                            escrow: Some(Box::new(escrow.clone())),
                        }]),
                    )
                    .await?;
                // Nothing awaited from here on: `pay_inner` dropped the
                // payment's attempt record as it returned.
                Ok(Tipped {
                    handle,
                    route: TipRoute::Escrow {
                        address: escrow.address,
                        epoch: escrow.epoch,
                        exhausted,
                    },
                    paid,
                })
            }
        }
    }

    /// Whether what `handle` resolves to as it is paid ([`Self::take_handle`])
    /// is the route the user confirmed: escrow, the very address shown, or,
    /// for a registered account shown with no bundle kept, a bundle of that
    /// account under that name key.
    fn check_tip_route(
        handle: &str,
        resolved: &Resolved,
        confirmed: &ConfirmedRoute,
    ) -> Result<(), Error> {
        match (resolved, confirmed) {
            (resolved, ConfirmedRoute::Escrow) if resolved.escrowed() => Ok(()),
            (Resolved::Registered { request, .. }, ConfirmedRoute::Registered { address })
                if request.opening.address() == *address =>
            {
                Ok(())
            }
            (
                Resolved::Registered { payee, key, .. },
                ConfirmedRoute::Account {
                    user_id,
                    key: shown,
                },
            ) if payee.user_id == *user_id && key == shown => Ok(()),
            _ => Err(Error::TipRouteChanged {
                handle: handle.to_owned(),
            }),
        }
    }

    /// Available slots for new claimable tips.
    pub fn escrow_capacity(&self) -> usize {
        self.wallet.escrow_capacity()
    }

    /// The payment IDs already created by this batch, in recipient order.
    pub fn tip_batch_ids(&self, batch: [u8; 16]) -> Vec<u64> {
        self.history()
            .iter()
            .filter(|transfer| transfer.tip_batch.is_some_and(|b| b.id == batch))
            .map(|transfer| transfer.id)
            .collect()
    }

    /// Pay a confirmed list on one sigil: each row a handle, its confirmed
    /// route and the amount that handle is tipped. Retrying the same batch
    /// returns its original IDs, and ordinary wallet publication and
    /// delivery finish the saved payments. Every route is checked before any
    /// batch coin is made. No bundle is taken before the list is known to
    /// be payable as far as can be told without one: positive amounts, a
    /// balance covering the total, and room for every escrow confirmed.
    pub async fn tip_many(
        &mut self,
        batch: [u8; 16],
        recipients: Vec<(String, ConfirmedRoute, Value)>,
    ) -> Result<Vec<u64>, Error> {
        if recipients.is_empty() || recipients.len() > MAX_TIP_RECIPIENTS {
            return Err(Error::BadTipBatch("expected 1 to 25 recipients"));
        }
        let mut seen = std::collections::HashSet::new();
        let recipients = recipients
            .into_iter()
            .map(|(handle, route, amount)| {
                let handle = Self::handle(&handle)?;
                if !seen.insert(handle.clone()) {
                    return Err(Error::BadTipBatch("duplicate handle"));
                }
                if amount.0 == 0 {
                    return Err(Error::BadTipBatch("tip amount must be positive"));
                }
                Ok((handle, route, amount))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        self.save_settled().await?;
        let mark = crate::history::TipBatch {
            id: batch,
            list: tip_list_digest(batch, &recipients, None),
        };
        let ids = self.tip_batch_ids(batch);
        if !ids.is_empty() {
            // Only the very list the token was paid for: every row's handle,
            // route, address and amount, and the order. Older wallets saved
            // one amount for all recipients and used a different digest.
            let recorded = self
                .transfer(ids[0])
                .and_then(|transfer| transfer.tip_batch);
            let verified = recorded.filter(|recorded| {
                let shared = recipients[0].2;
                *recorded == mark
                    || (recorded.id == batch
                        && recipients.iter().all(|(_, _, amount)| *amount == shared)
                        && recorded.list == tip_list_digest(batch, &recipients, Some(shared)))
            });
            if ids.len() != recipients.len()
                || verified.is_none()
                || !ids
                    .iter()
                    .zip(&recipients)
                    .all(|(&id, (handle, _, amount))| {
                        self.transfer(id).is_some_and(|transfer| {
                            transfer.tip.as_ref() == Some(handle)
                                && transfer.amount == *amount
                                && transfer.tip_batch == verified
                        })
                    })
            {
                return Err(Error::BadTipBatch(
                    "this token already names another payment",
                ));
            }
            return Ok(ids);
        }

        let escrow_count = recipients
            .iter()
            .filter(|(_, route, _)| *route == ConfirmedRoute::Escrow)
            .count();
        if escrow_count > self.escrow_capacity() {
            return Err(Error::EscrowsFull);
        }
        if escrow_count > 0 {
            self.kept_names_origin()?;
        }
        let total = recipients
            .iter()
            .try_fold(0u64, |total, (_, _, amount)| total.checked_add(amount.0))
            .ok_or(Error::Balance(BalanceError::Overflow))?;
        if Value(total) > self.wallet.balance() {
            return Err(Error::Balance(BalanceError::InsufficientBalance));
        }

        let status = if escrow_count == 0 {
            None
        } else {
            Some(self.names_client()?.status().await?)
        };
        let mut epoch = self.wallet.next_escrow_epoch();
        let mut payments = Vec::with_capacity(recipients.len());
        let mut tips = Vec::with_capacity(recipients.len());
        for (handle, confirmed, amount) in &recipients {
            let resolved = self.take_handle(handle, Some(confirmed)).await?;
            Self::check_tip_route(handle, &resolved, confirmed)?;
            let (request, escrow) = match resolved {
                // `take_handle` takes a named account's bundle, or fails.
                Resolved::Named { handle, .. } => return Err(Error::TipRouteChanged { handle }),
                Resolved::Registered { request, .. } => (*request, None),
                Resolved::NotRegistered { .. } | Resolved::Exhausted { .. } => {
                    let escrow =
                        self.new_escrow(handle, status.as_ref().expect("confirmed escrow"), epoch)?;
                    epoch += 1;
                    (self.escrow_request(&escrow)?, Some(Box::new(escrow)))
                }
            };
            payments.push(Self::tip_recipient(request, *amount));
            tips.push(Tipping {
                handle,
                escrow,
                batch: Some(mark),
            });
        }
        let paid = self
            .pay_inner(payments, Duration::ZERO, |_| async {}, true, Some(&tips))
            .await?;
        Ok(paid.ids)
    }

    /// The payment request a tip into `escrow` pays: its gift account's,
    /// naming the service's courier.
    fn escrow_request(&self, escrow: &Escrow<P>) -> Result<PaymentRequest, Error> {
        Gift::from_secret(
            &self.network,
            &self.wallet.escrow_secret(&escrow.handle, escrow.epoch),
        )?
        .request(&self.network, Some(escrow.courier.clone()))
    }

    /// Build the record for a new escrow at a preflighted, unused epoch.
    fn new_escrow(
        &self,
        handle: &str,
        status: &names::Status,
        epoch: u32,
    ) -> Result<Escrow<P>, Error> {
        let now = self.now();
        let names = self.kept_names_origin()?;
        let gift = Gift::from_secret(&self.network, &self.wallet.escrow_secret(handle, epoch))?;
        Ok(Escrow {
            handle: handle.to_owned(),
            epoch,
            address: gift.address,
            courier: status.courier.clone(),
            names,
            tipped_at: now,
            expires_at: now.map(|now| now + u64::from(status.escrow_days) * DAY),
            uploaded: false,
            state: EscrowState::Open,
            proof: None,
            sweep: None,
            refund: None,
        })
    }

    /// Whether escrow `at`'s account key is spent, on attested evidence.
    async fn escrow_spent(&self, at: usize) -> Result<bool, Error> {
        let Some(proofs) = self.proofs()? else {
            return Ok(false);
        };
        let escrow = &self.wallet.escrows()[at];
        let secret = self.wallet.escrow_secret(&escrow.handle, escrow.epoch);
        let keys = Gift::keys_of(&self.network, &secret)?;
        Self::account_key_published(&proofs, keys.first_nullifier(), keys.anchor()).await
    }

    /// Hand escrow `at`'s secret to the names service with its tip's coin
    /// proof, which the service credits to its copy of the account before
    /// it answers: an answer means the service holds the account funded,
    /// and only then is the record marked handed over. The service's answer
    /// names the deadline it honours claims to: the record takes it where
    /// it is earlier than its own, so that the wallet does not wait on a
    /// deadline the service has already passed (nor on a later one a
    /// service might name). Only the service the tip was escrowed with is
    /// handed the secret: with another configured, nothing is sent
    /// ([`Error::NamesServiceChanged`]).
    async fn upload_escrow(&mut self, at: usize) -> Result<(), Error> {
        let escrow = &self.wallet.escrows()[at];
        let configured = self.names_origin();
        if configured.as_deref() != Some(escrow.names.as_str()) {
            return Err(Error::NamesServiceChanged {
                handle: escrow.handle.clone(),
                escrowed: escrow.names.clone(),
                configured,
            });
        }
        let proof = escrow
            .proof
            .as_ref()
            .ok_or(Error::BadNameRequest(NOT_FINAL))?
            .to_string();
        let secret = self.wallet.escrow_secret(&escrow.handle, escrow.epoch);
        let escrowed = self
            .names_client()?
            .upload_escrow(&escrow.handle, &secret, &proof)
            .await?;
        let before = self.wallet.clone();
        let record = &mut self.wallet.escrows_mut()[at];
        record.uploaded = true;
        record.expires_at = Some(
            record
                .expires_at
                .map_or(escrowed.expires_at, |own| own.min(escrowed.expires_at)),
        );
        // Not saved, the record is handed over again next time (answered
        // as the same escrow).
        self.persist_or_restore(before).await
    }

    /// Hand the names service the escrowed tip at `address`
    /// ([`TipRoute::Escrow`]), as [`Self::refresh_tips`] hands over each
    /// final tip: its secret with the tip's coin proof, to the service the
    /// tip was escrowed with ([`Error::NamesServiceChanged`] otherwise).
    /// What a caller runs once [`Self::tip`] has returned. `Ok` if the
    /// service holds it, now or already; [`Error::BadNameRequest`] if the
    /// tip is not final yet (no proof kept: `refresh_tips` hands it over
    /// once it is); [`Error::NoTipWaiting`] if no open escrow of this
    /// wallet's is at `address`, or one whose take-back has begun or whose
    /// expiry has passed (`refresh_tips` takes those back instead).
    pub async fn hand_over_tip(&mut self, address: Address) -> Result<(), Error> {
        self.save_settled().await?;
        let now = self.now();
        let at = self
            .wallet
            .escrows()
            .iter()
            .position(|e| e.address == address && e.state == EscrowState::Open)
            .ok_or(Error::NoTipWaiting)?;
        let escrow = &self.wallet.escrows()[at];
        let due = matches!((now, escrow.expires_at), (Some(now), Some(at)) if now >= at);
        if due || self.sweep_signed(escrow)? {
            return Err(Error::NoTipWaiting);
        }
        if escrow.uploaded {
            return Ok(());
        }
        if escrow.proof.is_none() {
            return Err(Error::BadNameRequest(NOT_FINAL));
        }
        self.upload_escrow(at).await
    }

    /// Every escrowed tip, oldest first: the payments to this wallet's
    /// escrow accounts, with where each stands as this wallet last saw it
    /// ([`Self::refresh_tips`] looks again).
    pub fn tips(&self) -> Vec<Tip> {
        let escrows = self.wallet.escrows();
        let configured = self.names_origin();
        self.history()
            .iter()
            .filter(|t| t.direction == Direction::Sent)
            .filter_map(|t| {
                let escrow = escrows.iter().find(|e| e.address == t.counterparty)?;
                let status = match escrow.state {
                    EscrowState::Open if escrow.uploaded => TipStatus::Waiting,
                    EscrowState::Open => TipStatus::Landing,
                    EscrowState::Spent { .. } | EscrowState::TakeBackLost { .. } => {
                        TipStatus::Spent
                    }
                    EscrowState::TakenBack { expired: false, .. } => TipStatus::TakenBack,
                    EscrowState::TakenBack { expired: true, .. } => TipStatus::Refunded,
                };
                let open = matches!(status, TipStatus::Landing | TipStatus::Waiting);
                Some(Tip {
                    payment: t.id,
                    handle: escrow.handle.clone(),
                    escrow: escrow.address,
                    amount: t.amount,
                    timestamp: t.timestamp,
                    expires_at: open.then_some(escrow.expires_at).flatten(),
                    status,
                    other_service: (open && configured.as_deref() != Some(escrow.names.as_str()))
                        .then(|| escrow.names.clone()),
                })
            })
            .collect()
    }

    /// Take back the tip to `handle` in escrow `escrow` (one tip: its
    /// escrow account, [`Tip::escrow`]), or, with `None`, every tip to
    /// `handle` still in escrow: sweep each open escrow account's one coin
    /// back to a fresh request of this wallet's, and credit it here from the
    /// escrow account's own proof of it. A tip whose escrow account's key
    /// is spent since (claimed, or taken back by another copy of this
    /// wallet) is reported as [`Error::AlreadySwept`] and recorded spent
    /// ([`EscrowState::Spent`], or [`EscrowState::TakeBackLost`] naming the
    /// sweep this wallet had signed); one not final yet as
    /// [`Error::TipsLanding`], nothing swept;
    /// an escrow that is not an open one of `handle`'s as
    /// [`Error::NoTipWaiting`]. Each sweep is an ordinary payment by the
    /// escrow account, paid as [`Self::pay`] does for `timeout`.
    pub async fn take_back<S, F>(
        &mut self,
        handle: &str,
        escrow: Option<Address>,
        timeout: Duration,
        mut sleep: S,
    ) -> Result<Vec<TakenBack>, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let handle = Self::handle(handle)?;
        self.save_settled().await?;
        let open: Vec<usize> = (0..self.wallet.escrows().len())
            .filter(|&at| {
                let e = &self.wallet.escrows()[at];
                e.handle == handle
                    && e.state == EscrowState::Open
                    && escrow.is_none_or(|address| e.address == address)
            })
            .collect();
        if open.is_empty() {
            return Err(Error::NoTipWaiting);
        }
        let mut taken = Vec::new();
        for at in open {
            taken.push(
                self.take_back_escrow(at, false, timeout, &mut sleep)
                    .await?,
            );
        }
        Ok(taken)
    }

    /// Sweep escrow `at` back to this wallet, or finish a sweep of it cut
    /// short. The escrow account runs from its keyfile in the record if it
    /// has signed a sweep, else afresh from its secret, credited the tip's
    /// kept proof (or, without one, whatever its courier holds). A fresh
    /// sweep is signed only once the tip is credited to it; until then the
    /// take-back fails with [`Error::TipsLanding`], the record left open.
    ///
    /// The escrow account's storage is the record itself
    /// ([`EscrowStorage`]): each save it makes writes its keyfile into the
    /// record and saves this wallet's keyfile before returning, so its
    /// signed sweep is durable in this wallet's storage before the sigil is
    /// submitted, exactly as the account's own `publish` orders it for any
    /// wallet. A take-back cut short anywhere then resumes the same sigil,
    /// and one cut short after its sweep landed finds it finished and
    /// completes without another sweep.
    ///
    /// The sweep's coin is credited here from the escrow account's own
    /// handoff of it (pending, then its proof), not left to a courier, and
    /// the record keeps the account's keyfile until this wallet has credited
    /// the coin: a refund is never lost to a courier's retention.
    ///
    /// Where the network has a backup courier, a sweep reaches the
    /// publisher only once this wallet's backup was uploaded
    /// ([`Self::back_up`]) holding exactly that signed sweep and its refund
    /// address: a sender lost while the sweep awaits its block is restored
    /// with the sweep to resume and the address its refund pays. Each
    /// attempt first runs the escrow account allowed to submit nothing; the
    /// sweep it signs or resumes is saved and held
    /// ([`Error::SubmissionHeld`], naming that sweep), the backup is
    /// uploaded, and the account runs again allowed that sweep alone
    /// ([`Submission::Only`]). A sweep whose anchor went stale is signed
    /// again there, and the replacement is held in turn for a backup of its
    /// own. No backup uploaded in an earlier attempt or session is relied
    /// on. An upload that fails submits nothing and is returned; the sweep
    /// stays signed and saved, for the next attempt to back up and send, as
    /// does one still held after [`TAKE_BACK_ROUNDS`] runs. A backup refused
    /// as too large ([`Error::BackupTooLarge`]) never holds the wallet,
    /// which goes on from its keyfile alone, as [`Self::publish`] does for
    /// any sigil: that sweep is submitted.
    async fn take_back_escrow<S, F>(
        &mut self,
        at: usize,
        expired: bool,
        timeout: Duration,
        mut sleep: S,
    ) -> Result<TakenBack, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        if self.network.backup.is_none() {
            return Box::pin(self.take_back_once(
                at,
                expired,
                timeout,
                &mut sleep,
                Submission::Any,
            ))
            .await;
        }
        let mut allowed = None;
        for _ in 0..TAKE_BACK_ROUNDS {
            match Box::pin(self.take_back_once(
                at,
                expired,
                timeout,
                &mut sleep,
                Submission::Only(allowed),
            ))
            .await
            {
                Err(Error::SubmissionHeld { sigil }) => {
                    // Saved with the sweep in this wallet's keyfile; the
                    // upload holds both, or the sweep is not submitted.
                    match self.back_up().await {
                        Ok(()) => {}
                        // Goes on from the keyfile alone.
                        Err(Error::BackupTooLarge) => {}
                        Err(e) => return Err(e),
                    }
                    allowed = Some(sigil);
                }
                taken => return taken,
            }
        }
        // Signed again faster than the backup caught up: the sweep stays
        // signed and saved for the next attempt.
        Err(Error::SubmissionHeld {
            sigil: allowed.expect("every round held a sweep"),
        })
    }

    /// One attempt of [`Self::take_back_escrow`], the escrow account allowed
    /// to submit what `submission` allows; any other sweep it signs or
    /// resumes is saved in the record and held ([`Error::SubmissionHeld`]).
    async fn take_back_once<S, F>(
        &mut self,
        at: usize,
        expired: bool,
        timeout: Duration,
        sleep: S,
        submission: Submission,
    ) -> Result<TakenBack, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let escrow = self.wallet.escrows()[at].clone();
        let gift = Gift::from_secret(
            &self.network,
            &self.wallet.escrow_secret(&escrow.handle, escrow.epoch),
        )?;
        // A kept sweep that does not open is an error, never read as none:
        // starting afresh would drop the record of a signed sigil.
        let resuming = self.sweep_signed(&escrow)?;
        // The tip's coin: a fresh sweep waits for it.
        let tip = self
            .history()
            .iter()
            .find(|t| t.direction == Direction::Sent && t.counterparty == escrow.address)
            .map(|t| t.coin_id());
        // The sweep under way pays the request it was made for. A fresh
        // sweep pays a fresh address of this wallet's, issued once the tip
        // is found credited and saved with the sweep it pays (below),
        // through the escrow's own courier, which its record names: the
        // refund is credited here from the escrow account's own handoff,
        // so this wallet's own courier, or having none, does not matter.
        let resumed_to = self
            .wallet
            .request_at(self.network.chain, 0, None, None, None)?;
        if !resuming && escrow.sweep.is_some() {
            // An unsigned state left by an attempt cut short: start again.
            let before = self.wallet.clone();
            self.wallet.escrows_mut()[at].sweep = None;
            self.persist_or_restore(before).await?;
        }
        let chain = self.network.chain;
        let network = Network {
            courier: Some(escrow.courier.clone()),
            backup: None,
            ..self.network.clone()
        };
        let transport = self.transport.clone();
        let now = self.now();
        let window = self.network.consensus.uniqueness_window;
        let prover = self.wallet.prover().clone();
        let owner = std::sync::Arc::new(std::sync::Mutex::new(self.wallet.clone()));
        let storage = EscrowStorage {
            owner: owner.clone(),
            storage: self.storage.clone(),
            at,
            saved: Default::default(),
        };
        // Whether the owner holds a change none of the account's saves
        // wrote: one failed, or the refund address was issued after the last.
        let unsaved = storage.saved.clone();
        let issuer = owner.clone();
        // Whatever the escrow account saved is this wallet's, even if the
        // sweep is cut short here: the guard takes it back on every exit.
        let guard = WriteBack {
            wallet: &mut self.wallet,
            owner,
        };
        // Boxed: the escrow account's service and its sweep are large, and
        // unboxed they would sit in every caller's future, which a test
        // holds on its thread's stack.
        let swept = Box::pin(async {
            let mut account = Box::pin(WalletService::open_gift_with_prover(
                network,
                transport,
                Box::new(storage),
                &gift,
                prover,
            ))
            .await?;
            account.submission = submission;
            if !resuming {
                if let Some(proof) = &escrow.proof {
                    // Already credited, or not creditable: whether the tip
                    // is credited decides below.
                    let _ = Box::pin(
                        account.receive(Origin::Handoff(Handoff::Proof(Box::new(proof.clone())))),
                    )
                    .await;
                }
                let credited = |account: &WalletService<P>| {
                    tip.is_some_and(|coin| account.wallet.has_received(&coin))
                };
                if !credited(&account) {
                    // No proof kept (not final yet): the courier may hold
                    // the coin. One out of reach is no error here.
                    let _ = Box::pin(account.receive(Origin::Courier)).await;
                }
                if !credited(&account) {
                    // Swept by the handle's wallet already, or still landing.
                    let landing = if account.key_spent().await? {
                        Error::AlreadySwept
                    } else {
                        Error::TipsLanding {
                            handle: escrow.handle.clone(),
                        }
                    };
                    return Ok::<_, Error>((Err(landing), Value::default(), false, None, None));
                }
            }
            // A sweep already landed, its record left because this wallet
            // had not credited it yet, is finished: sweeping the closed
            // account again would only find nothing to sweep, and its coin
            // is credited below whether or not a courier holds it.
            let result = if resuming && account.sweep_landed() {
                Ok(Swept { delivered: true })
            } else {
                let to = if resuming {
                    resumed_to
                } else {
                    // Issued in the owner, so the account's first save,
                    // which writes the owner's keyfile, saves it with the
                    // signed sweep, before the sweep is submitted. Kept in
                    // the record: an attempt that stops before signing
                    // leaves it for the next, which sweeps to it rather
                    // than issue another.
                    let to = {
                        let mut owner = issuer.lock().unwrap();
                        let index = match escrow.refund {
                            Some(index) => index,
                            None => {
                                let index = owner.addresses_issued();
                                owner.new_address();
                                owner.escrows_mut()[at].refund = Some(index);
                                index
                            }
                        };
                        owner.request_at(chain, index, Some(escrow.courier.clone()), None, None)?
                    };
                    unsaved.mark_unsaved();
                    to
                };
                Box::pin(account.sweep_credited(&to, timeout, sleep)).await
            };
            let sweep = account
                .history()
                .iter()
                .rev()
                .find(|t| t.direction == Direction::Sent)
                .cloned();
            let amount = sweep.as_ref().map_or(Value::default(), |t| t.amount);
            let coin = sweep.as_ref().map(|t| t.coin_id());
            // The sweep's coin as the account hands it over: pending its
            // sigil while the receipt is held, its proof once it ratcheted.
            let refund = sweep.and_then(|t| {
                let handoff = match account.wallet.handoff(&t.coin_code(), window).ok()? {
                    CoinHandoff::Coin(proof) => Handoff::Proof(proof),
                    CoinHandoff::Pending(pending) => Handoff::Pending(pending),
                };
                Some((t.coin_id(), handoff))
            });
            let signed = account.wallet.ratchet_pending()
                || account.wallet.unconfirmed_payments().next().is_some()
                || account
                    .history()
                    .iter()
                    .any(|t| t.direction == Direction::Sent);
            Ok::<_, Error>((result, amount, signed, refund, coin))
        })
        .await;
        drop(guard);
        // The escrow account's saves went to storage as this wallet's: the
        // last of them is what storage holds, unless the owner changed after
        // it or a save failed, when nothing is known committed until this
        // wallet's next save ([`Self::ensure_saved`]).
        self.backup_due = true;
        let keyfile = self.wallet.to_keyfile();
        if unsaved.is_unsaved() {
            self.committed = None;
        } else if let Some(written) = unsaved.written() {
            self.committed = (written == keyfile).then(|| super::Committed {
                keyfile,
                balance: self.wallet.balance(),
                durable: true,
            });
        }
        let (result, amount, signed, refund, coin) = swept?;
        // Credit the refund from the account's handoff: received, and so
        // saved, before the record that proves it lets go of the keyfile.
        let mut credited = false;
        if result.is_ok()
            && let Some((coin, handoff)) = refund
        {
            if !self.wallet.has_received(&coin) {
                // Not creditable yet (its sigil not landed): kept pending,
                // or tried again next refresh.
                let _ = self.receive(Origin::Handoff(handoff)).await;
            }
            credited = self.wallet.has_received(&coin);
        }
        // Not saved, the record stays as it was, and the next refresh
        // finishes the take-back from it again.
        let before = self.wallet.clone();
        let record = &mut self.wallet.escrows_mut()[at];
        let outcome = match result {
            Ok(_) => {
                // Taken back when first seen so; a refresh that credits
                // the refund later keeps that time.
                if !matches!(record.state, EscrowState::TakenBack { .. }) {
                    record.state = EscrowState::TakenBack { at: now, expired };
                }
                record.proof = None;
                if credited {
                    record.sweep = None;
                }
                Ok(TakenBack {
                    handle: escrow.handle,
                    escrow: escrow.address,
                    amount,
                    credited,
                    expired,
                })
            }
            Err(Error::AlreadySwept) => {
                // A sweep this copy signed lost to another sigil under the
                // account's key: the record names it, and so does the list
                // that outlives the record, which is what lets a backup
                // holding it signed be replaced by this wallet. With none
                // signed, the key was spent by a sweep this copy never saw.
                record.state = match (signed, coin) {
                    (true, Some(sweep)) => EscrowState::TakeBackLost { at: now, sweep },
                    _ => EscrowState::Spent { at: now },
                };
                record.proof = None;
                record.sweep = None;
                if let EscrowState::TakeBackLost { sweep, .. } = record.state {
                    self.wallet.record_lost_sweep(sweep);
                }
                Err(Error::AlreadySwept)
            }
            Err(e) => {
                // Nothing signed: nothing to resume.
                if !signed {
                    record.sweep = None;
                }
                Err(e)
            }
        };
        self.persist_or_restore(before).await?;
        outcome
    }

    /// Bring the escrowed tips up to date, as a frontend's sync does: hand
    /// the service each tip that is final and not handed over yet (its
    /// secret with the tip's coin proof, [`Self::hand_over_tip`]), record a tip spent
    /// (its escrow account's key is spent, on evidence the pinned validator
    /// attests, and this wallet did not spend it: the handle's claim or
    /// another copy's take-back, [`EscrowState::Spent`]), finish a
    /// take-back cut short or whose refund is not credited
    /// yet, and take back every tip past its expiry, handed over or not. Each failure is reported and tried again
    /// next time; a proof is dropped only once its account is closed.
    pub async fn refresh_tips<S, F>(&mut self, timeout: Duration, mut sleep: S) -> Vec<TipChange>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let mut changes = Vec::new();
        // Nothing is decided on a change not saved yet: tried again next
        // time.
        if self.save_settled().await.is_err() {
            return changes;
        }
        let now = self.now();
        for at in 0..self.wallet.escrows().len() {
            let escrow = self.wallet.escrows()[at].clone();
            let (handle, address) = (escrow.handle.clone(), escrow.address);
            let failed = |error| TipChange::Failed {
                handle: handle.clone(),
                escrow: address,
                error,
            };
            let due = matches!((now, escrow.expires_at), (Some(now), Some(at)) if now >= at);
            let signed = match self.sweep_signed(&escrow) {
                Ok(signed) => signed,
                Err(e) => {
                    changes.push(failed(e));
                    continue;
                }
            };
            if signed {
                let expired = match escrow.state {
                    EscrowState::TakenBack { expired, .. } => expired,
                    _ => due,
                };
                changes.push(
                    match self
                        .take_back_escrow(at, expired, timeout, &mut sleep)
                        .await
                    {
                        Ok(taken) => TipChange::TakenBack(taken),
                        Err(Error::AlreadySwept) => TipChange::Spent {
                            handle: handle.clone(),
                            escrow: address,
                        },
                        Err(e) => failed(e),
                    },
                );
                continue;
            }
            if escrow.state != EscrowState::Open {
                continue;
            }
            if !escrow.uploaded && !due && escrow.proof.is_some() && self.network.names.is_some() {
                // Handed only to the service it was escrowed with: with
                // another configured, the tip stays landing, its secret
                // sent nowhere, and the user is told why.
                changes.push(match self.upload_escrow(at).await {
                    Err(Error::NamesServiceChanged { escrowed, .. }) => TipChange::OtherService {
                        handle: handle.clone(),
                        escrow: address,
                        escrowed,
                    },
                    Ok(()) => TipChange::Uploaded {
                        handle: handle.clone(),
                        escrow: address,
                    },
                    Err(e) => failed(e),
                });
            }
            // Only a final tip can have been swept by anyone: its account
            // needs its proof, or its coin, to be credited.
            if escrow.proof.is_some() {
                match self.escrow_spent(at).await {
                    Ok(true) => {
                        let before = self.wallet.clone();
                        let record = &mut self.wallet.escrows_mut()[at];
                        // Seen spent, by whom this copy cannot tell: it
                        // signed no sweep of its own. Not saved, it is
                        // seen again next time.
                        record.state = EscrowState::Spent { at: now };
                        record.proof = None;
                        changes.push(match self.persist_or_restore(before).await {
                            Ok(()) => TipChange::Spent {
                                handle: handle.clone(),
                                escrow: address,
                            },
                            Err(e) => failed(e),
                        });
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        changes.push(failed(e));
                        continue;
                    }
                }
            }
            if due {
                changes.push(
                    match self.take_back_escrow(at, true, timeout, &mut sleep).await {
                        Ok(taken) => TipChange::TakenBack(taken),
                        Err(Error::AlreadySwept) => TipChange::Spent {
                            handle: handle.clone(),
                            escrow: address,
                        },
                        Err(e) => failed(e),
                    },
                );
            }
        }
        changes
    }

    /// Sweep this escrow or gift account's credited balance to `to`, or
    /// finish a sweep of it cut short, as [`Self::sweep`] does but pulling
    /// no courier first: what a holder that credited the account itself
    /// runs — the names service on the escrow accounts it holds, a sender
    /// taking a tip back. A copy of the account another copy has moved past
    /// reports [`Error::AlreadySwept`].
    pub async fn sweep_credited<S, F>(
        &mut self,
        to: &PaymentRequest,
        timeout: Duration,
        sleep: S,
    ) -> Result<Swept, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let swept = self.sweep_with(Some(to), timeout, sleep, false).await?;
        // A sweep resumed here was published again: hand its coin over
        // pending at once rather than at its ratchet, as `pay` does.
        if self.holds_receipt() {
            self.deliver_pending().await;
        }
        Ok(swept)
    }

    /// Whether this account's next key is spent in the ledger, on evidence
    /// the pinned validator attests (false with no proof services): for a
    /// gift or escrow account that has not swept, another copy of it has.
    pub async fn key_spent(&self) -> Result<bool, Error> {
        match self.proofs()? {
            Some(proofs) => {
                let (nullifier, anchor) = (self.wallet.next_nullifier(), self.wallet.anchor());
                Self::account_key_published(&proofs, nullifier, anchor).await
            }
            None => Ok(false),
        }
    }

    /// Whether this escrow or gift account has swept and every sweep it made
    /// has landed and been delivered: nothing signed is left to finish.
    pub fn sweep_settled(&self) -> bool {
        let mut sent = self
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Sent)
            .peekable();
        sent.peek().is_some()
            && sent.all(|t| t.proof_delivered)
            && !self.wallet.ratchet_pending()
            && self.wallet.unconfirmed_payments().next().is_none()
    }

    /// Whether this escrow or gift account has swept and every sweep it
    /// made has landed and been ratcheted on, delivered or not: nothing
    /// signed is left to finish, and each sweep's coin has its proof.
    pub fn sweep_landed(&self) -> bool {
        self.history()
            .iter()
            .any(|t| t.direction == Direction::Sent)
            && !self.wallet.ratchet_pending()
            && self.wallet.unconfirmed_payments().next().is_none()
    }

    /// Where an X sign-in starts at the names service. The address names
    /// no key: the sign-in ends at the service's app with a one-time code
    /// for the verified account, which [`Self::register_name`] then binds
    /// to this wallet's name key.
    pub async fn name_login_url(&self) -> Result<String, Error> {
        let client = self.names_client()?;
        let status = client.status().await?;
        Ok(client.login_url(&status))
    }

    /// [`Self::name_login_url`] for the CLI ([`NamesClient::cli_login_url`]):
    /// the sign-in ends at the names service's result page, which shows the
    /// `name register` command for its code, naming the service that issued
    /// it for the CLI to compare with [`Self::names_origin`] before sending
    /// the code.
    pub async fn cli_name_login_url(&self) -> Result<String, Error> {
        let client = self.names_client()?;
        let status = client.status().await?;
        Ok(client.cli_login_url(&status))
    }

    /// Bind the X account a sign-in's one-time `code` names to this
    /// wallet's name key for that account ([`Wallet::name_key`] of
    /// `account`, the account's numeric id as the sign-in's return gave
    /// it), in a call signed by that key and naming the id: the service
    /// refuses an id that is not the code's account (`409 account`), so no
    /// account is ever bound to the key of another. An account bound to
    /// another key is refused (`409 bound`) unless `replace`, which rekeys
    /// it and drops the bundles the old key signed. Then
    /// [`Self::top_up_bundles`] for the handle it answers.
    pub async fn register_name(
        &self,
        code: &str,
        account: &str,
        replace: bool,
    ) -> Result<names::Registration, Error> {
        let account = Self::account_id(account)?;
        let replace_arg = if replace { "true" } else { "false" };
        let signed = self.signed(
            &account,
            "register",
            names::REGISTER_HANDLE,
            &[code, replace_arg, &account],
        )?;
        let mut registration = self
            .names_client()?
            .register(&signed, code, replace, &account)
            .await?;
        registration.account = Self::checked_account(registration.account)?;
        if registration.account.user_id != account {
            return Err(Error::BadNameRequest(
                "the service bound another account than the one asked",
            ));
        }
        Ok(registration)
    }

    /// An X account's numeric id as a caller names it: 1 to 32 ASCII
    /// digits ([`crate::wallet::is_x_id`]), else [`Error::BadAccount`].
    fn account_id(account: &str) -> Result<String, Error> {
        crate::wallet::is_x_id(account)
            .then(|| account.to_owned())
            .ok_or(Error::BadAccount)
    }

    /// An account as the service answered it, its handle read as any
    /// handle is (lowercase) and its X id digits: an answer naming anything
    /// else is refused, so nothing a service says of an account can reorder
    /// or hide what a frontend or the CLI prints beside it.
    fn checked_account(mut account: names::Account) -> Result<names::Account, Error> {
        account.handle = Self::handle(&account.handle)?;
        if !crate::wallet::is_x_id(&account.user_id) {
            return Err(Error::BadNameRequest("the account's X id is not a number"));
        }
        Ok(account)
    }

    /// A call `purpose` as `handle`, signed by this wallet's name key for
    /// the X account `account` (an id [`Self::account_id`] took), for this
    /// wallet's network: a names service of another refuses it (`409
    /// network`), so nothing of this wallet's is bound, uploaded or paid out
    /// on a network whose addresses it cannot use.
    fn signed(
        &self,
        account: &str,
        purpose: &str,
        handle: &str,
        arguments: &[&str],
    ) -> Result<Signed, Error> {
        Ok(Signed::new(
            &self.wallet.name_key(account),
            &self.network.id(),
            purpose,
            handle,
            self.clock_now()?,
            arguments,
        ))
    }

    /// The X account `handle` names at the names service, if this wallet
    /// holds it: the service's `/key` answer for the handle (taking no
    /// bundle) names an account whose id, with this wallet's seed, derives
    /// the very key the service binds to it ([`Wallet::name_key`]).
    /// `None` for a handle no wallet has registered, or one another
    /// wallet's key holds. How a caller that knows only a handle (one typed
    /// after a restore, a CLI command) finds the account it acts as: the
    /// service is trusted for nothing here, since a key it names that this
    /// wallet did not derive matches nothing.
    pub async fn own_account(&self, handle: &str) -> Result<Option<String>, Error> {
        let handle = Self::handle(handle)?;
        let Some(named) = self.names_client()?.key(&handle).await? else {
            return Ok(None);
        };
        if !crate::wallet::is_x_id(&named.user_id) {
            return Ok(None);
        }
        let ours = self.wallet.name_key(&named.user_id).derive_pubkey();
        Ok((names::parse_key(&named.key) == Some(ours)).then_some(named.user_id))
    }

    /// The name `handle` as the service holds it for this wallet's key for
    /// `account`: refused unless a sign-in bound the handle's account to
    /// it.
    pub async fn name_account(&self, handle: &str, account: &str) -> Result<names::Account, Error> {
        let handle = Self::handle(handle)?;
        let account = Self::account_id(account)?;
        let signed = self.signed(&account, "account", &handle, &[])?;
        Self::checked_account(self.names_client()?.account(&signed).await?)
    }

    /// The upload hint the service keeps for this wallet's name key for
    /// `account` ([`names::IssuedHint`]): the highest address its uploads
    /// named, asked as no handle ([`names::REGISTER_HANDLE`]), so the key
    /// alone finds it, whatever became of the handles it was bound to.
    pub async fn name_issued(&self, account: &str) -> Result<names::IssuedHint, Error> {
        let account = Self::account_id(account)?;
        let signed = self.signed(&account, "issued", names::REGISTER_HANDLE, &[])?;
        Ok(self.names_client()?.issued(&signed).await?)
    }

    /// Take up the upload hint the service keeps for this wallet's name key
    /// for `account` ([`Self::name_issued`]): what a wallet restored from a
    /// keyfile or backup saved before its last upload runs, for each X
    /// account it linked, so that it watches every address a sender may
    /// have been given for it and never uploads one again. Whether it moved
    /// the addresses issued (and saved that), and the couriers its uploads
    /// named ([`names::Issued::couriers`]), each read from a bundle that
    /// key signed: tips to those addresses were delivered there, which may
    /// not be the courier this wallet names now, so the caller pulls from
    /// each ([`Self::set_courier`] and [`Self::receive`]). A courier named
    /// in anything else is passed over. Any failure, the service out of
    /// reach included, is returned, for the caller to try again: nothing is
    /// taken up until it succeeds.
    pub async fn recover_issued(&mut self, account: &str) -> Result<Recovered, Error> {
        let account = Self::account_id(account)?;
        self.save_settled().await?;
        let Some(issued) = self.name_issued(&account).await?.issued else {
            return Ok(Recovered::default());
        };
        let moved = self.take_up_issued(&issued).await?;
        Ok(Recovered {
            moved,
            couriers: self.issued_couriers(&account, &issued),
        })
    }

    /// The couriers `issued` names in bundles this wallet's name key for
    /// `account` signed for this network, each once, in its order.
    fn issued_couriers(&self, account: &str, issued: &names::Issued) -> Vec<String> {
        let key = self.wallet.name_key(account).derive_pubkey();
        let mut couriers: Vec<String> = Vec::new();
        for bundle in issued.couriers.iter().take(names::ISSUED_COURIERS) {
            let Some(request) = names::open_bundle(&key, &self.network.id(), bundle) else {
                continue;
            };
            let Ok(request) = self.parse_request(request) else {
                continue;
            };
            if let Some(courier) = request.courier
                && !couriers.contains(&courier)
            {
                couriers.push(courier);
            }
        }
        couriers
    }

    /// Count this wallet's addresses issued through the one `issued` names,
    /// and save that, when the hint unmasks to an index of this wallet's at
    /// that address beyond those it has issued: one derivation, however far
    /// ahead. Another wallet's hint moves nothing. A save that fails undoes
    /// the count here too ([`Self::persist_or_restore`]), so the next
    /// attempt takes the hint up again rather than find it taken.
    async fn take_up_issued(&mut self, issued: &names::Issued) -> Result<bool, Error> {
        match parse_address(&issued.address) {
            Some(address) => self.take_up(address, &issued.hint).await,
            None => Ok(false),
        }
    }

    /// Keep the service holding bundles for `handle`, the X account
    /// `account`'s: when fewer than `low` are unused, upload requests on
    /// fresh addresses naming this wallet's courier, signed by the
    /// account's name key, up to the service's maximum but never
    /// more than [`names::MAX_TOP_UP`] per upload. The addresses are issued
    /// and saved as a pending batch. A refused upload, or one whose answer
    /// never came, leaves them for the next top-up, which
    /// uploads them again before it issues any more, as far as the key's
    /// hint shows none was taken since ([`PendingUpload`]), and only for the
    /// account the batch was built for: a top-up for another account
    /// passes such a batch over (its addresses stay issued and watched,
    /// never uploaded under two accounts' keys). Every address a batch
    /// names is recorded as handed the service for the account
    /// ([`crate::NamedRange`]) in the save that issues it. An upload
    /// refused `409 used` names an address the service never takes again:
    /// that batch is retired (its addresses stay issued and watched, never
    /// uploaded again) and the next attempt uploads fresh ones. Run after
    /// the sign-in and whenever the wallet syncs.
    ///
    /// First, whatever it uploads, the wallet takes up the highest address
    /// its earlier uploads named ([`names::Account::issued`]): a wallet
    /// restored from a keyfile saved before an upload counts every address
    /// up to it issued again, and saves that, so it watches each one the
    /// service may still hand a sender ([`Self::receive`] from its courier)
    /// and never uploads one of them again. The upload names the hint it
    /// read ([`names::Bundles::previous`]); refused because another copy's
    /// upload moved the hint meanwhile (`409 issued`), the wallet reads the
    /// account again, takes the new hint up and uploads anew, up to
    /// [`UPLOAD_ATTEMPTS`] times in all.
    ///
    /// A handle bound to another wallet's key, or to none, is refused
    /// (`403 key`, `404 not_registered`) as before, but only once this
    /// wallet has taken up its own uploads' addresses from the hint the
    /// service keeps for the account's key ([`Self::recover_issued`]): a wallet the
    /// handle was bound to, restored from a keyfile saved before its
    /// uploads, still watches the addresses senders were given for it. Until
    /// that hint is read, the call fails with whatever stopped it (the
    /// service out of reach, say), never with the refusal, so a caller
    /// that lets the handle go on the refusal does so only once the hint
    /// is taken up.
    pub async fn top_up_bundles(
        &mut self,
        handle: &str,
        account: &str,
        low: u32,
    ) -> Result<names::Account, Error> {
        let handle = Self::handle(handle)?;
        let id = Self::account_id(account)?;
        self.save_settled().await?;
        // Whichever call is refused for the key — the account's first
        // read, the upload, or the read after `409 issued` — the hint is
        // taken up first.
        match self.top_up(&handle, &id, low).await {
            Err(
                refused @ Error::Names(names::ClientError::Refused {
                    status: 403 | 404, ..
                }),
            ) => {
                self.recover_issued(&id).await?;
                Err(refused)
            }
            result => result,
        }
    }

    /// [`Self::top_up_bundles`], short of taking the hint up on a refusal.
    async fn top_up(&mut self, handle: &str, id: &str, low: u32) -> Result<names::Account, Error> {
        let mut account = self.name_account(handle, id).await?;
        let mut attempts = 0;
        loop {
            attempts += 1;
            if let Some(issued) = &account.issued {
                let issued = issued.clone();
                self.take_up_issued(&issued).await?;
            }
            if account.unused >= low.min(account.max_bundles) {
                return Ok(account);
            }
            if self.network.courier.is_none() {
                return Err(Error::MissingConfig(
                    "a courier is required for bundles: senders deliver to it",
                ));
            }
            let fresh = (account.max_bundles.saturating_sub(account.unused) as usize)
                .min(names::MAX_TOP_UP);
            if fresh == 0 {
                return Ok(account);
            }
            let previous = account.issued.as_ref().map(|i| i.address.clone());
            // The addresses an earlier batch issued that no accepted upload
            // named go first, then fresh ones. The batch is signed and
            // encoded, and the call signed, before anything is issued: a
            // batch that cannot be made (a courier too long for a request,
            // say) issues none. Then the batch is kept as pending, its
            // fresh addresses issued, and both saved, before the upload
            // names them.
            let reusable = self.reusable_pending(id, account.issued.as_ref());
            let first = self.wallet.addresses_issued();
            let mut indexes: Vec<u32> = reusable.iter().copied().take(fresh).collect();
            let fresh_count = (fresh - indexes.len()) as u32;
            indexes.extend(first..first + fresh_count);
            let last = *indexes.last().expect("a batch of one at least");
            let key = self.wallet.name_key(id);
            let network = self.network.id();
            let sign = |index: u32| -> Result<String, Error> {
                let request = self
                    .wallet
                    .request_at(
                        self.network.chain,
                        index,
                        self.network.courier.clone(),
                        None,
                        None,
                    )?
                    .encode()?;
                Ok(names::sign_bundle(&key, &network, &request))
            };
            let bundles = indexes
                .iter()
                .map(|&index| sign(index))
                .collect::<Result<Vec<_>, _>>()?;
            let bundles = names::Bundles {
                bundles,
                last_resort: None,
                issued: Some(self.wallet.payout_hint(last)),
                previous: previous.clone(),
            };
            // Signed with each bundle's role, which the bundle itself does
            // not carry.
            let signed = self.signed(id, "bundles", handle, &names::bundles_arguments(&bundles))?;
            let client = self.names_client()?;
            let origin = self.kept_names_origin()?;
            // Pending: this batch and whatever reusable it did not take,
            // built against the hint just read, at this service.
            let mut pending: Vec<u32> = reusable.iter().copied().skip(indexes.len()).collect();
            pending.extend(&indexes);
            pending.sort_unstable();
            let kept = PendingUpload {
                account: id.to_owned(),
                names: origin.clone(),
                indexes: pending,
                previous: previous.filter(|p| p.len() <= PENDING_PREVIOUS_CHARS),
            };
            let before = self.wallet.clone();
            if fresh_count > 0 {
                self.wallet.issue_through(last);
            }
            self.wallet
                .record_named(id, crate::NamedUse::Bundle, &indexes);
            self.wallet.set_upload_pending(Some(kept.clone()));
            if self.wallet != before {
                self.persist_or_restore(before).await?;
            }
            match client.upload_bundles(&signed, &bundles).await {
                Ok(uploaded) => {
                    // Taken: what is left pending is what this batch did
                    // not use. A save that fails here leaves the batch
                    // pending, which the next top-up drops, finding the
                    // hint at its last address.
                    let before = self.wallet.clone();
                    let left: Vec<u32> = kept
                        .indexes
                        .iter()
                        .copied()
                        .filter(|i| !indexes.contains(i))
                        .collect();
                    self.wallet.set_upload_pending(Some(PendingUpload {
                        account: id.to_owned(),
                        names: origin.clone(),
                        indexes: left,
                        previous: Some(hex::encode(self.wallet.address_at(last).to_bytes())),
                    }));
                    let _ = self.persist_or_restore(before).await;
                    return Self::checked_account(uploaded);
                }
                Err(names::ClientError::Refused { status: 409, error })
                    if error == "issued" && attempts < UPLOAD_ATTEMPTS =>
                {
                    account = self.name_account(handle, id).await?;
                }
                // An address the service has handed out or replaced, which
                // it never takes again: no upload naming this batch can
                // ever be taken. It is retired — its addresses stay issued
                // and watched, never uploaded again — and the next attempt
                // uploads fresh ones. The service said nothing changed, so
                // the account just read still stands.
                Err(names::ClientError::Refused { status: 409, error }) if error == "used" => {
                    let before = self.wallet.clone();
                    self.wallet.set_upload_pending(None);
                    self.persist_or_restore(before).await?;
                    if attempts >= UPLOAD_ATTEMPTS {
                        return Err(names::ClientError::Refused { status: 409, error }.into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The pending batch's addresses ([`PendingUpload`]) that a top-up
    /// reading `issued`, the key's upload hint, may upload again: every one
    /// while the hint is still the one the batch was built against (no
    /// upload was taken since, this batch's included); those past it when
    /// the hint has moved to an address of this wallet's (an upload, this
    /// batch's or another copy's, names nothing past its own hint, and the
    /// hint only ever moves up); and none when it moved to one this wallet
    /// cannot read, which nothing it uploads names; and none when the batch
    /// was built for another account than `account`, whose key signed it,
    /// or for another names service than the one configured now, whose
    /// hint it was built against: its addresses never reach a second
    /// service.
    /// Those passed over stay issued and are watched as every issued
    /// address is: never uploaded again, they cost at most one batch.
    fn reusable_pending(&self, account: &str, issued: Option<&names::Issued>) -> Vec<u32> {
        let Some(pending) = self.wallet.upload_pending().filter(|pending| {
            pending.account == account
                && self.names_origin().as_deref() == Some(pending.names.as_str())
        }) else {
            return Vec::new();
        };
        if pending.previous.as_deref() == issued.map(|i| i.address.as_str()) {
            return pending.indexes.clone();
        }
        let through = issued.and_then(|i| {
            self.wallet
                .hinted_index(parse_address(&i.address)?, &i.hint)
        });
        match through {
            Some(through) => pending
                .indexes
                .iter()
                .copied()
                .filter(|&i| i > through)
                .collect(),
            None => Vec::new(),
        }
    }

    /// One page of the tips the service holds in escrow for `handle`, those
    /// after escrow `after` (from the first with `None`), asked as its
    /// name by the key of `account`: [`names::TIPS_PAGE`] at most, within
    /// [`names::TIPS_PAGE_BYTES`].
    async fn tips_page(
        &self,
        handle: &str,
        account: &str,
        after: Option<&str>,
    ) -> Result<names::Tips, Error> {
        let signed = self.signed(account, "tips", handle, &names::tips_arguments(after))?;
        Ok(self.names_client()?.tips(&signed, after).await?)
    }

    /// Where the page after `page`, which started after `after`, starts:
    /// `None` once the listing is done, or if the service names no escrow
    /// past the ones already read (so a listing always moves forward).
    fn next_page(after: Option<&str>, page: &names::Tips) -> Option<String> {
        page.next
            .clone()
            .filter(|next| !page.tips.is_empty() && after.is_none_or(|after| next.as_str() > after))
    }

    /// The tips the service holds in escrow for `handle`, asked as its name
    /// by the key of `account`, each claimed one with its payout while that
    /// key has not acknowledged it ([`Self::collect_payouts`]): every page
    /// of the listing, up to [`MAX_PAGES`].
    pub async fn waiting_tips(
        &self,
        handle: &str,
        account: &str,
    ) -> Result<Vec<names::WaitingTip>, Error> {
        let handle = Self::handle(handle)?;
        let account = Self::account_id(account)?;
        let mut tips = Vec::new();
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let page = self.tips_page(&handle, &account, after.as_deref()).await?;
            let next = Self::next_page(after.as_deref(), &page);
            tips.extend(page.tips);
            match next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(tips)
    }

    /// Fetch and credit the payouts of this wallet's claims for `handle`:
    /// the service lists each claim's sweep, to the name key that claimed
    /// it, with its handoff, until that key says the coin is credited. Each
    /// listed handoff is received as any handoff ([`Self::receive`]): a
    /// proof credits, a pending coin is kept until its sigil lands. Once a
    /// payout's coin is credited in this wallet and saved, and, where the
    /// network has a backup courier, a backup holding it is uploaded
    /// ([`Self::back_up`], tried here), the service is told
    /// ([`names::NamesClient::received`]) and drops it, with the claim's
    /// hint that a wallet restored from an older backup finds its address
    /// by. A payout not credited yet is listed again next time, however
    /// long that is, and so is one credited whose backup upload failed
    /// (`awaiting_backup`) or whose acknowledgement the service did not
    /// confirm ([`PayoutState::Credited`] `acknowledged: false`), which the
    /// next call backs up and acknowledges again: a caller collects for a
    /// handle until every payout there is acknowledged, not only credited. The
    /// listing is read a page at a time, each page's payouts credited and
    /// acknowledged before the next is asked for. Nothing is kept here
    /// between calls: what the service lists is what is owed. The handle
    /// need not be bound to this wallet any more: the service lists a key
    /// the payouts it claimed whoever the handle names now. `account` is
    /// the X account whose key claimed them.
    pub async fn collect_payouts(
        &mut self,
        handle: &str,
        account: &str,
    ) -> Result<Vec<Payout>, Error> {
        let handle = Self::handle(handle)?;
        let account = Self::account_id(account)?;
        self.collect_as(&handle, &account).await
    }

    /// [`Self::collect_payouts`] under every handle at once, asked as no
    /// handle ([`names::REGISTER_HANDLE`]): every payout the service keeps
    /// for this wallet's name key for `account`, whatever handle each tip
    /// was claimed under, found by the key alone. What a wallet restored
    /// where it does not know the handles it claimed under runs, for each
    /// account it linked ([`Payout::handle`] names each). A payout to an
    /// address past those its keyfile counts is found from the claim's
    /// hint, as any.
    pub async fn collect_owed(&mut self, account: &str) -> Result<Vec<Payout>, Error> {
        let account = Self::account_id(account)?;
        self.collect_as(names::REGISTER_HANDLE, &account).await
    }

    /// The payouts listed to calls signed as `handle`, or as no handle, by
    /// the key of `account`.
    async fn collect_as(&mut self, handle: &str, account: &str) -> Result<Vec<Payout>, Error> {
        let handle = handle.to_owned();
        self.save_settled().await?;
        let mut payouts = Vec::new();
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let page = self.tips_page(&handle, account, after.as_deref()).await?;
            payouts.extend(self.collect(&handle, account, &page.tips).await);
            match Self::next_page(after.as_deref(), &page) {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(payouts)
    }

    /// Count this wallet's addresses as issued up to `address`, and save
    /// that, when the claim that named it carried `hint` and it is this
    /// wallet's address at the index the hint gives but not yet issued here
    /// (a wallet restored from a keyfile saved before the claim): whether
    /// it did. However far ahead the address is, this costs one derivation.
    /// A save that fails undoes the count here too
    /// ([`Self::persist_or_restore`]) and is returned, so the next attempt
    /// takes the address up again rather than find it taken.
    async fn take_up(&mut self, address: Address, hint: &str) -> Result<bool, Error> {
        match self.wallet.hinted_index(address, hint) {
            Some(index) if index >= self.wallet.addresses_issued() => {
                let before = self.wallet.clone();
                self.wallet.issue_through(index);
                self.persist_or_restore(before).await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Whether a restore reads this wallet as it is now, so the names
    /// service may be told of a payout credited in it: its keyfile is saved
    /// and, where the network has a backup courier, the backup there is
    /// this wallet ([`Self::back_up`]: every saved change marks the backup
    /// due, and an upload succeeds only once the courier holds it). A
    /// backup the courier refuses as too large ([`Error::BackupTooLarge`])
    /// never holds the credit, so it is not held, as for any other failed
    /// upload: the service keeps the payout and the claim's hint listed,
    /// which is what a wallet restored from the last backup the courier
    /// took finds the payout by.
    async fn credit_held(&mut self) -> bool {
        self.save_settled().await.is_ok() && self.back_up().await.is_ok()
    }

    /// [`Self::collect_payouts`] from one page of a listing, signed by the
    /// key of `account`.
    async fn collect(
        &mut self,
        handle: &str,
        account: &str,
        listing: &[names::WaitingTip],
    ) -> Vec<Payout> {
        let mut payouts = Vec::new();
        let mut credited = Vec::new();
        for tip in listing {
            let Some(payout) = &tip.payout else {
                continue;
            };
            let coin: Option<CoinId> = hex::decode(&payout.coin)
                .ok()
                .and_then(|b| b.try_into().ok());
            let address = parse_address(&payout.to);
            let is_in = |s: &Self| coin.is_some_and(|c| s.wallet.has_received(&c));
            let state = if is_in(self) {
                PayoutState::Credited {
                    acknowledged: false,
                    awaiting_backup: false,
                }
            } else if let Some(handoff) = &payout.handoff {
                match handoff.parse::<Handoff<P>>() {
                    Ok(handoff @ (Handoff::Proof(_) | Handoff::Pending(_))) => {
                        let mut result = self.receive(Origin::Handoff(handoff.clone())).await;
                        // An address issued, and saved, before the claim, that
                        // a wallet restored from an earlier keyfile has not
                        // issued yet: taken up again from the claim's hint,
                        // the payout is its own.
                        if matches!(result, Err(ref e) if wrong_recipient(e))
                            && let (Some(address), Some(hint)) = (address, payout.hint.as_deref())
                        {
                            match self.take_up(address, hint).await {
                                Ok(true) => result = self.receive(Origin::Handoff(handoff)).await,
                                Ok(false) => {}
                                // Not saved: taken up again next time.
                                Err(e) => result = Err(e),
                            }
                        }
                        match result {
                            Ok(_)
                            | Err(
                                Error::Wallet(WalletError::Balance(BalanceError::AlreadyReceived))
                                | Error::Balance(BalanceError::AlreadyReceived),
                            ) => {
                                if is_in(self) {
                                    PayoutState::Credited {
                                        acknowledged: false,
                                        awaiting_backup: false,
                                    }
                                } else {
                                    PayoutState::Arriving
                                }
                            }
                            Err(e) => PayoutState::Failed(e),
                        }
                    }
                    _ => PayoutState::Failed(Error::BadHandoff),
                }
            } else {
                PayoutState::Arriving
            };
            if matches!(state, PayoutState::Credited { .. }) {
                credited.push(tip.escrow.clone());
            }
            payouts.push(Payout {
                escrow: tip.escrow.clone(),
                handle: tip.handle.clone().unwrap_or_else(|| handle.to_owned()),
                address,
                coin,
                amount: Value(payout.amount),
                state,
            });
        }
        // Told, the service drops the payout and the claim's hint with it:
        // what lets a wallet restored from an older backup find the
        // address. So it is told only once whatever a restore reads holds
        // the credit; until then the payout stays listed, and the next
        // collection backs up and tells it again.
        if !credited.is_empty() && !self.credit_held().await {
            for payout in &mut payouts {
                if let PayoutState::Credited {
                    awaiting_backup, ..
                } = &mut payout.state
                {
                    *awaiting_backup = true;
                }
            }
            return payouts;
        }
        for batch in acknowledgements(&credited) {
            let arguments: Vec<&str> = batch.iter().map(String::as_str).collect();
            // Settled only once the service answers: a failure leaves them
            // listed, credited but not acknowledged, and the next
            // collection acknowledges them again.
            let confirmed = match (
                self.signed(account, "received", handle, &arguments),
                self.names_client(),
            ) {
                (Ok(signed), Ok(client)) => client.received(&signed, batch).await.is_ok(),
                _ => false,
            };
            if confirmed {
                for payout in &mut payouts {
                    if batch.contains(&payout.escrow) {
                        payout.state = PayoutState::Credited {
                            acknowledged: true,
                            awaiting_backup: false,
                        };
                    }
                }
            }
        }
        payouts
    }

    /// Claim every tip waiting for `handle`, after collecting the payouts of
    /// earlier claims ([`Self::collect_payouts`]), a page of the listing at
    /// a time: one request of this wallet's for each escrow account, which
    /// the service sweeps to. The request is on a fresh address, saved
    /// before the claim goes out (a save that fails sends nothing and
    /// returns the error), and names the service's courier
    /// (`/names/status`), the only one it delivers a sweep to, whichever
    /// courier this wallet's own requests name; the claim carries the
    /// address's index, masked ([`Wallet::payout_hint`]), which the service
    /// lists back with the payout. The service sweeps an escrow account
    /// once, to the first claim it takes, and lists that sweep's payout to
    /// this wallet's key until this wallet says it is credited: so a claim
    /// whose answer is lost, refused or never sent leaves nothing to track
    /// here. Whatever came of it, the next listing shows the escrow waiting
    /// (claim it again), or its payout (collected), or closed, or gone. An
    /// accepted claim's handoff, when its answer carries one, is received at
    /// once. At most [`MAX_CLAIMS`] tips are claimed in one call, however
    /// many the service lists: the rest wait for the next call. Each
    /// accepted claim is on an address of its own, and so is each whose
    /// outcome is unknown (no answer, or a refusal the service may give
    /// after recording it, [`claim_refused`]): either may be swept to. A
    /// claim the service refused outright leaves its address to the call's
    /// next claim, so such refusals issue one address a call. Signed by
    /// the key of `account`, the X account linked as `handle`; each claim's
    /// address is recorded as handed the service for that account
    /// ([`crate::NamedRange`]) in the save that issues it.
    pub async fn claim_tips(&mut self, handle: &str, account: &str) -> Result<Claims, Error> {
        let handle = Self::handle(handle)?;
        let account = Self::account_id(account)?;
        let client = self.names_client()?;
        self.save_settled().await?;
        let mut claims = Claims::default();
        let mut courier: Option<String> = None;
        // The address of a claim this call made that the service refused
        // outright, which the next claim names again rather than issue
        // another.
        let mut spare: Option<u32> = None;
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let page = self.tips_page(&handle, &account, after.as_deref()).await?;
            claims
                .payouts
                .extend(self.collect(&handle, &account, &page.tips).await);
            for tip in page
                .tips
                .iter()
                .filter(|tip| tip.state == names::TipState::Waiting)
                .take(MAX_CLAIMS.saturating_sub(claims.attempts.len()))
            {
                let courier = match &courier {
                    Some(courier) => courier.clone(),
                    None => courier.insert(client.status().await?.courier).clone(),
                };
                // Everything that can fail on its own is done before the
                // address is issued and saved, so a claim that could never
                // be made issues none. A claim refused outright leaves its
                // address to the next: such refusals cost one address a
                // call.
                let index = spare.unwrap_or(self.wallet.addresses_issued());
                let address = self.wallet.address_at(index);
                let hint = self.wallet.payout_hint(index);
                let request = self
                    .wallet
                    .request_at(self.network.chain, index, Some(courier), None, None)?
                    .encode()?;
                let signed =
                    self.signed(&account, "claim", &handle, &[&tip.escrow, &request, &hint])?;
                if spare.is_none() {
                    let before = self.wallet.clone();
                    let issued = self.wallet.new_address();
                    debug_assert_eq!(issued, address);
                    self.wallet
                        .record_named(&account, crate::NamedUse::Claim, &[index]);
                    self.persist_or_restore(before).await?;
                }
                let result = client
                    .claim(&signed, &tip.escrow, &request, &hint)
                    .await
                    .map_err(Error::from);
                // Only a claim the service refused outright leaves its
                // address to the next: one whose outcome is unknown (its
                // answer lost, or a refusal that may come after the claim
                // was recorded) may yet be swept to it, and stays its own.
                spare = result
                    .as_ref()
                    .err()
                    .filter(|e| claim_refused(e))
                    .map(|_| index);
                let mut coin = None;
                if let Ok(names::Claimed {
                    handoff: Some(handoff),
                    ..
                }) = &result
                    && let Ok(handoff @ Handoff::Pending(_) | handoff @ Handoff::Proof(_)) =
                        handoff.parse::<Handoff<P>>()
                {
                    coin = handoff_coin(&handoff);
                    // Best effort: the listing carries it until it is credited.
                    let _ = self.receive(Origin::Handoff(handoff)).await;
                }
                claims.attempts.push(ClaimAttempt {
                    escrow: tip.escrow.clone(),
                    amount: Value(tip.amount),
                    address,
                    coin,
                    result,
                });
            }
            match Self::next_page(after.as_deref(), &page) {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(claims)
    }
}

/// The most uploads one [`WalletService::top_up_bundles`] makes: another
/// copy's upload moving the hint between its read and its upload has it
/// read and upload again, a few times at most.
pub const UPLOAD_ATTEMPTS: u32 = 3;

/// The most pages of a listing one call reads ([`WalletService::waiting_tips`],
/// [`WalletService::collect_payouts`], [`WalletService::claim_tips`]): a
/// bound on the work a service's answers can ask of one call, far above
/// what a service holding `max_escrows` lists.
const MAX_PAGES: usize = 1_000;

/// The most tips one [`WalletService::claim_tips`] claims: each accepted
/// one issues and saves an address, so a service's listing never makes one
/// call allocate more. The service holds at most `max_escrows_per_handle` (100 by
/// default) waiting for a handle.
pub const MAX_CLAIMS: usize = 100;

/// Whether a claim's failure is one of the service's refusals made before
/// it records anything for the claim, so that no sweep can ever pay its
/// address: the call's arguments refused (`400 hint`, `request`, `body`,
/// `handle`, `401 signature`), the name not this key's (`403 key`, `404
/// not_registered`), the escrow not one to claim (`404 escrow`, `409
/// claimed`, `410 expired`), or its key spent by another sweep (`410
/// taken_back`). Anything else — no answer, an answer lost, a `502
/// failed` or `503 storage` the service may give after it recorded the
/// claim, any other status or word — leaves the claim's outcome unknown.
fn claim_refused(error: &Error) -> bool {
    let Error::Names(names::ClientError::Refused { status, error }) = error else {
        return false;
    };
    matches!(
        (*status, error.as_str()),
        (400, "hint" | "request" | "body" | "handle")
            | (401, "signature")
            | (403, "key")
            | (404, "escrow" | "not_registered")
            | (409, "claimed")
            | (410, "expired" | "taken_back")
    )
}

/// The `received` calls that acknowledge `credited`: batches of at most
/// [`names::MAX_RECEIVED`], the most the service takes in one.
fn acknowledgements(credited: &[String]) -> std::slice::Chunks<'_, String> {
    credited.chunks(names::MAX_RECEIVED)
}

/// The digest a tip list's payments record ([`crate::history::TipBatch`]):
/// the token, then each row's handle (normalised), route (0 escrow, 1 a
/// direct tip with the address it pays) and amount, in order. The old
/// digest put its shared amount before the count and omitted each row's
/// amount. Only use it to check history written by an earlier wallet.
fn tip_list_digest(
    batch: [u8; 16],
    recipients: &[(String, ConfirmedRoute, Value)],
    legacy_amount: Option<Value>,
) -> [u8; 32] {
    let mut bytes = b"glass tip list".to_vec();
    bytes.extend_from_slice(&batch);
    if let Some(amount) = legacy_amount {
        bytes.extend_from_slice(&amount.0.to_le_bytes());
    }
    bytes.extend_from_slice(&(recipients.len() as u64).to_le_bytes());
    for (handle, route, amount) in recipients {
        bytes.extend_from_slice(&(handle.len() as u64).to_le_bytes());
        bytes.extend_from_slice(handle.as_bytes());
        match route {
            ConfirmedRoute::Escrow => bytes.push(0),
            ConfirmedRoute::Registered { address } => {
                bytes.push(1);
                bytes.extend_from_slice(&address.to_bytes());
            }
            ConfirmedRoute::Account { user_id, key } => {
                bytes.push(2);
                bytes.extend_from_slice(&(user_id.len() as u64).to_le_bytes());
                bytes.extend_from_slice(user_id.as_bytes());
                bytes.extend_from_slice(&key.to_bytes());
            }
        }
        if legacy_amount.is_none() {
            bytes.extend_from_slice(&amount.0.to_le_bytes());
        }
    }
    glass_core::hash::hash(glass_core::hash::Untagged, &[&bytes])
}

/// The coin a handoff carries.
fn handoff_coin<P: AccountProver>(handoff: &Handoff<P>) -> Option<CoinId> {
    match handoff {
        Handoff::Pending(pending) => Some(pending.coin.coin.id()),
        Handoff::Proof(proof) => Some(proof.coin.id()),
        _ => None,
    }
}

/// An address from its hex, as the names service writes it.
fn parse_address(hex: &str) -> Option<Address> {
    hex::decode(hex)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .map(Address)
}

/// Whether a coin was refused as paying an address not this wallet's.
fn wrong_recipient(error: &Error) -> bool {
    matches!(
        error,
        Error::Wallet(WalletError::Balance(BalanceError::WrongRecipient))
            | Error::Balance(BalanceError::WrongRecipient)
    )
}

/// Why a tip's escrow cannot go to the service yet
/// ([`WalletService::hand_over_tip`]).
const NOT_FINAL: &str = "the tip is not final yet: the names service is handed its escrow, with the tip's coin proof, once it is";

impl<P: AccountProver> WalletService<P> {
    /// Whether `escrow`'s saved escrow account has signed a sweep (or saved
    /// one's coin): a take-back of it resumes rather than starts. A kept
    /// sweep that does not open is an error, not a sweep unsigned: the
    /// record is left as it is.
    fn sweep_signed(&self, escrow: &Escrow<P>) -> Result<bool, Error> {
        match &escrow.sweep {
            None => Ok(false),
            Some(_) => Ok(self.wallet.escrow_account(escrow)?.signed_a_sweep()),
        }
    }
}

/// The storage of an escrow account a take-back runs: the record's `sweep`
/// holds it without its seed ([`Wallet::escrow_record`]), which a load
/// derives again from the owner's ([`Wallet::escrow_account`]), and saving
/// it saves the owning wallet's keyfile, so the escrow account's pending
/// signed state is as durable as the owner's own and no backup of the owner
/// holds the escrow account's seed.
struct EscrowStorage<P: AccountProver> {
    owner: std::sync::Arc<std::sync::Mutex<Wallet<P>>>,
    storage: std::sync::Arc<dyn Storage>,
    at: usize,
    /// Whether the owner holds a change its last save did not write.
    saved: std::sync::Arc<SaveState>,
}

/// Whether an owner changed through an [`EscrowStorage`] holds a change not
/// saved (a save that failed, or a change made since the last one), and the
/// owner's keyfile its last save that succeeded wrote.
#[derive(Default)]
struct SaveState {
    unsaved: std::sync::atomic::AtomicBool,
    written: std::sync::Mutex<Option<Vec<u8>>>,
}

impl SaveState {
    fn mark_unsaved(&self) {
        self.unsaved
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn mark_saved(&self, keyfile: Vec<u8>) {
        *self.written.lock().unwrap() = Some(keyfile);
        self.unsaved
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_unsaved(&self) -> bool {
        self.unsaved.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn written(&self) -> Option<Vec<u8>> {
        self.written.lock().unwrap().clone()
    }
}

impl<P: AccountProver + 'static> Storage for EscrowStorage<P>
where
    Wallet<P>: MaybeSendSync,
{
    fn load(&self) -> crate::transport::BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        let saved = {
            let owner = self.owner.lock().unwrap();
            let escrow = &owner.escrows()[self.at];
            match escrow.sweep {
                None => Ok(None),
                Some(_) => owner
                    .escrow_account(escrow)
                    .map(|account| Some(account.to_keyfile()))
                    .map_err(|_| StorageError::from("the escrow record does not open")),
            }
        };
        Box::pin(async move { saved })
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> crate::transport::BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            let prover = self.owner.lock().unwrap().prover().clone();
            let account = Wallet::from_keyfile_with_prover(bytes, prover)
                .map_err(|_| StorageError::from("the escrow account's keyfile does not open"))?;
            let keyfile = {
                let mut owner = self.owner.lock().unwrap();
                let record = owner.escrow_record(&account);
                if record.len() > crate::ESCROW_SWEEP_BYTES {
                    return Err("the escrow account is larger than a record keeps".into());
                }
                owner.escrows_mut()[self.at].sweep = Some(record);
                owner.count_revision();
                owner.to_keyfile()
            };
            // Changed in memory either way: unsaved until a save writes it.
            self.saved.mark_unsaved();
            self.storage.save(&keyfile).await?;
            self.saved.mark_saved(keyfile);
            Ok(())
        })
    }

    fn describe(&self) -> String {
        format!("an escrow record in {}", self.storage.describe())
    }
}

/// Puts the owning wallet, with what the escrow account saved into it, back
/// in its service when a take-back ends, however it ends.
struct WriteBack<'a, P: AccountProver> {
    wallet: &'a mut Wallet<P>,
    owner: std::sync::Arc<std::sync::Mutex<Wallet<P>>>,
}

impl<P: AccountProver> Drop for WriteBack<'_, P> {
    fn drop(&mut self) {
        *self.wallet = self.owner.lock().unwrap().clone();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::storage::MemoryStorage;
    use crate::transport::{Response, TransportError};
    use std::sync::{Arc, Mutex as StdMutex};

    /// A names service that answers `account` as told and records every
    /// `bundles` upload, refusing the next `refuse` of them `409 issued`.
    struct Service {
        account: StdMutex<serde_json::Value>,
        uploads: StdMutex<Vec<names::Bundles>>,
        refuse: StdMutex<u32>,
        /// `account` answered `403 key` while set.
        moved: StdMutex<bool>,
        /// What `issued` answers; out of reach while `None`.
        issued: StdMutex<Option<serde_json::Value>>,
        /// Answers for calls whose URL ends with the path given, taken
        /// before any other: status and body.
        answers: StdMutex<Vec<(String, u16, serde_json::Value)>>,
        /// Every URL asked, in order.
        asked: StdMutex<Vec<String>>,
        /// Whether an upload refused `409 issued` sets `moved`.
        move_on_refusal: StdMutex<bool>,
        /// The account an upload refused `409 issued` leaves, as another
        /// copy's upload moving the hint would.
        rehint: StdMutex<Option<serde_json::Value>>,
        /// Addresses an upload naming any of is refused `409 used`, as the
        /// service's `used.bin` refuses them.
        used: StdMutex<Vec<Address>>,
        /// Calls whose URL ends with the path given whose answer is lost
        /// (a transport error), after they were recorded.
        lost: StdMutex<Vec<String>>,
    }

    impl Service {
        fn new(account: serde_json::Value, refuse: u32) -> Arc<Self> {
            Arc::new(Self {
                account: StdMutex::new(account),
                uploads: StdMutex::new(Vec::new()),
                refuse: StdMutex::new(refuse),
                moved: StdMutex::new(false),
                issued: StdMutex::new(Some(serde_json::json!({ "issued": null }))),
                answers: StdMutex::new(Vec::new()),
                asked: StdMutex::new(Vec::new()),
                move_on_refusal: StdMutex::new(false),
                rehint: StdMutex::new(None),
                used: StdMutex::new(Vec::new()),
                lost: StdMutex::new(Vec::new()),
            })
        }

        /// Answer calls to `path` with `status` and `body` from now on.
        fn answer(&self, path: &str, status: u16, body: serde_json::Value) {
            let mut answers = self.answers.lock().unwrap();
            answers.retain(|(p, ..)| p != path);
            answers.push((path.into(), status, body));
        }

        fn answered(&self, url: &str) -> Option<Response> {
            self.asked.lock().unwrap().push(url.to_owned());
            let answers = self.answers.lock().unwrap();
            let (_, status, body) = answers.iter().find(|(p, ..)| url.ends_with(p.as_str()))?;
            Some(Response {
                status: *status,
                body: body.to_string().into_bytes(),
                date: None,
            })
        }

        fn asked(&self, path: &str) -> usize {
            let asked = self.asked.lock().unwrap();
            asked.iter().filter(|url| url.ends_with(path)).count()
        }
    }

    /// Storage whose saves fail while `failing` is set, and whose loads
    /// fail while `unreadable` is; while `after_write` is set, saves write
    /// and then fail, as one whose directory cannot be synced does.
    #[derive(Default)]
    struct Flaky {
        inner: MemoryStorage,
        failing: std::sync::atomic::AtomicBool,
        unreadable: std::sync::atomic::AtomicBool,
        after_write: std::sync::atomic::AtomicBool,
    }

    impl Flaky {
        fn set(&self, failing: bool, unreadable: bool) {
            use std::sync::atomic::Ordering::SeqCst;
            self.failing.store(failing, SeqCst);
            self.unreadable.store(unreadable, SeqCst);
        }

        fn fail_after_write(&self, on: bool) {
            self.after_write
                .store(on, std::sync::atomic::Ordering::SeqCst);
        }

        async fn saved(&self) -> Wallet {
            Wallet::from_keyfile(&self.inner.load().await.unwrap().unwrap()).unwrap()
        }
    }

    impl Storage for Arc<Flaky> {
        fn load(&self) -> crate::transport::BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async { Err("the disk cannot be read".into()) });
            }
            self.inner.load()
        }

        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> crate::transport::BoxFuture<'a, Result<(), StorageError>> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async { Err("the disk is full".into()) });
            }
            if self.after_write.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async move {
                    self.inner.save(bytes).await?;
                    Err("the directory could not be synced".into())
                });
            }
            self.inner.save(bytes)
        }

        fn describe(&self) -> String {
            "flaky".into()
        }
    }

    impl crate::transport::Transport for Service {
        fn request<'a>(
            &'a self,
            method: &'static str,
            url: &'a str,
            _: Option<String>,
            body: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            match method {
                "GET" => self.get(url, max_body),
                "PUT" => self.put(url, "application/octet-stream", body, max_body),
                _ => self.post(url, "application/octet-stream", body, max_body),
            }
        }

        fn get<'a>(
            &'a self,
            url: &'a str,
            _: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            let answered = self.answered(url);
            Box::pin(async move { answered.ok_or_else(|| "no service".into()) })
        }

        fn post<'a>(
            &'a self,
            url: &'a str,
            _: &'static str,
            body: Vec<u8>,
            _: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            // Every upload is recorded, whatever it is answered.
            let upload = url.ends_with("/bundles");
            if upload {
                self.uploads
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
            }
            if self
                .lost
                .lock()
                .unwrap()
                .iter()
                .any(|p| url.ends_with(p.as_str()))
            {
                self.asked.lock().unwrap().push(url.to_owned());
                return Box::pin(async { Err("the answer was lost".into()) });
            }
            if upload {
                let used = self.used.lock().unwrap().clone();
                let named = uploaded(self.uploads.lock().unwrap().last().unwrap());
                if named.iter().any(|a| used.contains(a)) {
                    return Box::pin(async {
                        Ok(Response {
                            status: 409,
                            body: br#"{"error":"used"}"#.to_vec(),
                            date: None,
                        })
                    });
                }
            }
            if let Some(response) = self.answered(url) {
                return Box::pin(async move { Ok(response) });
            }
            let account = self.account.lock().unwrap().clone();
            if url.ends_with("/issued") {
                let issued = self.issued.lock().unwrap().clone();
                return Box::pin(async move {
                    match issued {
                        Some(issued) => Ok(Response {
                            status: 200,
                            body: issued.to_string().into_bytes(),
                            date: None,
                        }),
                        None => Err("out of reach".into()),
                    }
                });
            }
            if url.ends_with("/account") && *self.moved.lock().unwrap() {
                return Box::pin(async {
                    Ok(Response {
                        status: 403,
                        body: br#"{"error":"key"}"#.to_vec(),
                        date: None,
                    })
                });
            }
            if upload {
                let mut refuse = self.refuse.lock().unwrap();
                if *refuse > 0 {
                    *refuse -= 1;
                    if *self.move_on_refusal.lock().unwrap() {
                        *self.moved.lock().unwrap() = true;
                    }
                    if let Some(account) = self.rehint.lock().unwrap().clone() {
                        *self.account.lock().unwrap() = account;
                    }
                    return Box::pin(async {
                        Ok(Response {
                            status: 409,
                            body: br#"{"error":"issued"}"#.to_vec(),
                            date: None,
                        })
                    });
                }
            }
            Box::pin(async move {
                Ok(Response {
                    status: 200,
                    body: account.to_string().into_bytes(),
                    date: None,
                })
            })
        }

        fn put<'a>(
            &'a self,
            url: &'a str,
            content_type: &'static str,
            body: Vec<u8>,
            max: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.post(url, content_type, body, max)
        }
    }

    async fn wallet_at(service: &Arc<Service>) -> WalletService {
        let network = Network {
            publisher: "http://publisher.test".into(),
            vrpc: None,
            archive: None,
            courier: Some("https://courier.test".into()),
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: glass_core::parameters::Consensus::new(4, 8),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: Some("http://names.test/names".into()),
        };
        let mut wallet =
            WalletService::create(network, service.clone(), Box::new(MemoryStorage::new()))
                .await
                .unwrap()
                .0;
        wallet.set_clock(Box::new(|| 1_000_000));
        wallet
    }

    fn account(max_bundles: u32, issued: Option<names::Issued>) -> serde_json::Value {
        full(0, false, max_bundles, issued)
    }

    fn full(
        unused: u32,
        last_resort: bool,
        max_bundles: u32,
        issued: Option<names::Issued>,
    ) -> serde_json::Value {
        serde_json::to_value(names::Account {
            handle: "carol".into(),
            user_id: "9".into(),
            unused,
            last_resort,
            max_bundles,
            issued,
        })
        .unwrap()
    }

    /// Whether `address` is one of the addresses `wallet` has issued.
    fn owns(wallet: &WalletService, address: Address) -> bool {
        (0..wallet.wallet().addresses_issued()).any(|i| wallet.wallet().address_at(i) == address)
    }

    /// A bundle of `wallet`'s for its address at `index`, naming `courier`
    /// and signed by the name key `key`.
    fn bundle_of(wallet: &WalletService, index: u32, courier: &str, key: &PrivateKey) -> String {
        let request = wallet
            .wallet()
            .request_at(Chain::Local, index, Some(courier.into()), None, None)
            .unwrap()
            .encode()
            .unwrap();
        names::sign_bundle(key, &wallet.network.id(), &request)
    }

    /// The addresses of an upload's bundles, last resort last.
    fn uploaded(upload: &names::Bundles) -> Vec<Address> {
        upload
            .bundles
            .iter()
            .chain(&upload.last_resort)
            .map(|r| {
                PaymentRequest::decode(names::bundle_request(r))
                    .unwrap()
                    .opening
                    .address()
            })
            .collect()
    }

    /// However many bundles the service says it keeps, one top-up issues
    /// and signs at most [`names::MAX_TOP_UP`] pairwise ones and names the
    /// highest address's hint.
    #[tokio::test]
    async fn a_top_up_allocates_no_more_than_the_wallets_own_bound() {
        let service = Service::new(account(u32::MAX, None), 0);
        let mut carol = wallet_at(&service).await;
        let before = carol.wallet().addresses_issued();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let upload = service.uploads.lock().unwrap()[0].clone();
        assert_eq!(upload.bundles.len(), names::MAX_TOP_UP);
        assert!(upload.last_resort.is_none());
        let issued = carol.wallet().addresses_issued();
        assert_eq!(issued - before, names::MAX_TOP_UP as u32);
        assert_eq!(
            uploaded(&upload).last(),
            Some(&carol.wallet().address_at(issued - 1))
        );
        assert_eq!(
            upload.issued.as_deref(),
            Some(carol.wallet().payout_hint(issued - 1).as_str())
        );
    }

    /// A wallet restored from a keyfile saved before its last upload counts
    /// the addresses that upload named issued again, from the hint the
    /// service keeps: it watches them for tips, and its next upload names
    /// none of them. Another wallet's hint, or one for another address,
    /// moves nothing.
    #[tokio::test]
    async fn a_restored_wallet_takes_up_the_addresses_its_uploads_named() {
        let service = Service::new(account(3, None), 0);
        let mut carol = wallet_at(&service).await;
        let before = carol.wallet().to_keyfile();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let first = service.uploads.lock().unwrap()[0].clone();
        let top = *uploaded(&first).last().unwrap();
        let issued = names::Issued {
            address: hex::encode(top.to_bytes()),
            hint: first.issued.clone().unwrap(),
            couriers: Vec::new(),
        };
        // Restored from before the upload, it has issued none of them.
        let mut restored = wallet_at(&service).await;
        restored.wallet = Wallet::from_keyfile(&before).unwrap();
        assert!(!uploaded(&first).iter().any(|a| owns(&restored, *a)));
        let count = restored.wallet().addresses_issued();
        // A hint that is not its own is passed over.
        let stranger = wallet_at(&service).await;
        let foreign = names::Issued {
            address: hex::encode(stranger.wallet().address_at(30).to_bytes()),
            hint: stranger.wallet().payout_hint(30),
            couriers: Vec::new(),
        };
        let mut wrong = issued.clone();
        wrong.address = hex::encode(restored.wallet().address_at(40).to_bytes());
        for hint in [foreign, wrong] {
            *service.account.lock().unwrap() = full(3, true, 3, Some(hint));
            restored.top_up_bundles("carol", "7", 1).await.unwrap();
            assert_eq!(restored.wallet().addresses_issued(), count);
        }
        // Its own is taken up, and saved, even when nothing is uploaded.
        *service.account.lock().unwrap() = full(3, false, 3, Some(issued.clone()));
        restored.top_up_bundles("carol", "7", 1).await.unwrap();
        assert!(uploaded(&first).iter().all(|a| owns(&restored, *a)));
        let saved = Wallet::from_keyfile(&restored.storage.load().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            saved.addresses_issued(),
            restored.wallet().addresses_issued()
        );
        assert_eq!(service.uploads.lock().unwrap().len(), 1);
        *service.account.lock().unwrap() = account(3, Some(issued));
        restored.top_up_bundles("carol", "7", 1).await.unwrap();
        let second = service.uploads.lock().unwrap()[1].clone();
        assert!(
            uploaded(&second)
                .iter()
                .all(|a| !uploaded(&first).contains(a))
        );
    }

    /// However many payouts one page credited, each `received` call names
    /// at most the service's limit, and together they name every one, once.
    #[test]
    fn acknowledgements_fit_the_services_limit() {
        let credited: Vec<String> = (0..2 * names::MAX_RECEIVED + 1)
            .map(|i| format!("{i:064x}"))
            .collect();
        let batches: Vec<&[String]> = acknowledgements(&credited).collect();
        assert_eq!(
            batches.iter().map(|b| b.len()).collect::<Vec<_>>(),
            [names::MAX_RECEIVED, names::MAX_RECEIVED, 1]
        );
        assert_eq!(batches.concat(), credited);
        assert_eq!(acknowledgements(&[]).count(), 0);
    }

    /// An escrow record whose kept sweep does not decode is never treated
    /// as unsigned: a take-back of it fails, and the bytes stay as they
    /// were, however often it is tried.
    #[tokio::test]
    async fn a_take_back_never_clears_a_sweep_it_cannot_read() {
        let service = Service::new(account(3, None), 0);
        let mut erin = wallet_at(&service).await;
        let gift =
            Gift::from_secret(erin.network(), &erin.wallet().escrow_secret("erin", 0)).unwrap();
        let unreadable = vec![7u8; 40];
        assert!(erin.wallet.add_escrow(Escrow {
            handle: "erin".into(),
            epoch: 0,
            address: gift.address,
            courier: "https://courier.test".into(),
            names: "http://names.test".into(),
            tipped_at: None,
            expires_at: Some(0),
            uploaded: true,
            state: EscrowState::Open,
            proof: None,
            sweep: Some(unreadable.clone()),
            refund: None,
        }));
        for _ in 0..2 {
            assert!(
                erin.take_back("erin", None, Duration::ZERO, |_| async {})
                    .await
                    .is_err()
            );
            assert_eq!(erin.wallet().escrows()[0].sweep, Some(unreadable.clone()));
            let changes = erin.refresh_tips(Duration::ZERO, |_| async {}).await;
            assert!(
                changes
                    .iter()
                    .all(|c| matches!(c, TipChange::Failed { .. })),
                "{changes:?}"
            );
            assert_eq!(erin.wallet().escrows()[0].sweep, Some(unreadable.clone()));
        }
    }

    /// A wallet whose handle is bound elsewhere now takes up its own hint
    /// before its top-up is refused `403 key`; while the hint cannot be
    /// read (the service out of reach), the top-up fails with that, never
    /// with the refusal a frontend would unlink the handle on.
    #[tokio::test]
    async fn a_top_up_refused_for_the_key_waits_for_the_hint() {
        let service = Service::new(account(3, None), 0);
        let mut carol = wallet_at(&service).await;
        let before = carol.wallet().to_keyfile();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let first = service.uploads.lock().unwrap()[0].clone();
        let issued = names::Issued {
            address: hex::encode(uploaded(&first).last().unwrap().to_bytes()),
            hint: first.issued.clone().unwrap(),
            couriers: Vec::new(),
        };
        let mut restored = wallet_at(&service).await;
        restored.wallet = Wallet::from_keyfile(&before).unwrap();
        *service.moved.lock().unwrap() = true;
        *service.issued.lock().unwrap() = None;
        let refused = |r: &Result<names::Account, Error>| {
            matches!(
                r,
                Err(Error::Names(names::ClientError::Refused {
                    status: 403,
                    ..
                }))
            )
        };
        let result = restored.top_up_bundles("carol", "7", 1).await;
        assert!(!refused(&result), "{result:?}");
        assert!(!uploaded(&first).iter().any(|a| owns(&restored, *a)));
        *service.issued.lock().unwrap() = Some(serde_json::json!({ "issued": issued }));
        assert!(refused(&restored.top_up_bundles("carol", "7", 1).await));
        assert!(uploaded(&first).iter().all(|a| owns(&restored, *a)));
    }

    /// An account the service answers is shown only with a handle and a
    /// numeric X id: one naming anything else, a direction override say,
    /// is refused.
    #[tokio::test]
    async fn an_account_naming_no_handle_or_x_id_is_refused() {
        let named = |handle: &str, user_id: &str| {
            let mut account = full(3, true, 3, None);
            account["handle"] = handle.into();
            account["user_id"] = user_id.into();
            account
        };
        let service = Service::new(named("CaRoL", "9"), 0);
        let carol = wallet_at(&service).await;
        assert_eq!(
            carol.name_account("carol", "7").await.unwrap().handle,
            "carol"
        );
        for (handle, user_id) in [
            ("\u{202e}carol", "9"),
            ("carol", "9\u{202e}"),
            ("carol", ""),
        ] {
            *service.account.lock().unwrap() = named(handle, user_id);
            let answer = carol.name_account("carol", "7").await;
            assert!(answer.is_err(), "{handle:?} {user_id:?}: {answer:?}");
        }
    }

    /// A hint taken up whose save fails is not counted taken up: the next
    /// attempt, once storage works again, takes it up and saves it.
    #[tokio::test]
    async fn a_hint_whose_save_failed_is_taken_up_again() {
        let service = Service::new(account(3, None), 0);
        let mut carol = wallet_at(&service).await;
        let before = carol.wallet().to_keyfile();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let first = service.uploads.lock().unwrap()[0].clone();
        let issued = names::Issued {
            address: hex::encode(uploaded(&first).last().unwrap().to_bytes()),
            hint: first.issued.clone().unwrap(),
            couriers: Vec::new(),
        };
        *service.account.lock().unwrap() = full(3, true, 3, Some(issued));
        let storage = Arc::new(Flaky::default());
        storage.inner.save(&before).await.unwrap();
        let mut restored = WalletService::open(
            carol.network.clone(),
            service.clone(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        restored.set_clock(Box::new(|| 1_000_000));
        storage
            .failing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(restored.top_up_bundles("carol", "7", 1).await.is_err());
        storage
            .failing
            .store(false, std::sync::atomic::Ordering::SeqCst);
        restored.top_up_bundles("carol", "7", 1).await.unwrap();
        let saved = Wallet::from_keyfile(&storage.load().await.unwrap().unwrap()).unwrap();
        assert!(
            uploaded(&first)
                .iter()
                .all(|a| (0..saved.addresses_issued()).any(|i| saved.address_at(i) == *a))
        );
    }

    /// An upload refused because another copy's upload moved the hint
    /// meanwhile (`409 issued`) is made again on the account read afresh,
    /// on addresses past any the refused one named, a few times at most.
    #[tokio::test]
    async fn a_top_up_refused_for_a_moved_hint_uploads_again() {
        let service = Service::new(account(3, None), 1);
        let mut carol = wallet_at(&service).await;
        let stranger = wallet_at(&service).await;
        let read = names::Issued {
            address: hex::encode(stranger.wallet().address_at(30).to_bytes()),
            hint: stranger.wallet().payout_hint(30),
            couriers: Vec::new(),
        };
        *service.account.lock().unwrap() = account(3, Some(read.clone()));
        // The refusal: the hint moved to one this wallet cannot read.
        let moved = names::Issued {
            address: hex::encode(stranger.wallet().address_at(40).to_bytes()),
            hint: stranger.wallet().payout_hint(40),
            couriers: Vec::new(),
        };
        *service.rehint.lock().unwrap() = Some(account(3, Some(moved.clone())));
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let uploads = service.uploads.lock().unwrap().clone();
        assert_eq!(uploads.len(), 2);
        assert_eq!(uploads[0].previous.as_deref(), Some(read.address.as_str()));
        assert_eq!(uploads[1].previous.as_deref(), Some(moved.address.as_str()));
        assert!(
            uploaded(&uploads[1])
                .iter()
                .all(|a| !uploaded(&uploads[0]).contains(a))
        );
        // Refused every time: it gives up after its last attempt.
        *service.refuse.lock().unwrap() = 10;
        assert!(matches!(
            carol.top_up_bundles("carol", "7", 1).await,
            Err(Error::Names(names::ClientError::Refused {
                status: 409,
                ..
            }))
        ));
        assert_eq!(
            service.uploads.lock().unwrap().len(),
            2 + UPLOAD_ATTEMPTS as usize
        );
    }

    /// An upload the service refuses (`503 storage`, here) leaves its batch
    /// pending, in the keyfile too: every later top-up, after a restart as
    /// well, uploads the same addresses and issues none, however often it
    /// is refused, so refusals cost one batch at most. Once an upload is
    /// taken, the next top-up issues afresh.
    #[tokio::test]
    async fn a_refused_upload_is_uploaded_again_on_the_same_addresses() {
        let service = Service::new(account(4, None), 0);
        let (mut carol, storage) = flaky_at(&service).await;
        service.answer("/bundles", 503, serde_json::json!({ "error": "storage" }));
        let before = carol.wallet().addresses_issued();
        for _ in 0..3 {
            assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
        }
        let issued = carol.wallet().addresses_issued();
        assert_eq!(issued - before, 4, "one batch of four pairwise bundles");
        assert_eq!(storage.saved().await.addresses_issued(), issued);
        let uploads = service.uploads.lock().unwrap().clone();
        assert_eq!(uploads.len(), 3);
        assert!(uploads.iter().all(|u| uploaded(u) == uploaded(&uploads[0])));
        // A restart keeps the batch.
        let mut carol = WalletService::open(
            carol.network.clone(),
            service.clone(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        carol.set_clock(Box::new(|| 1_000_000));
        service.answers.lock().unwrap().clear();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let taken = service.uploads.lock().unwrap().last().cloned().unwrap();
        assert_eq!(uploaded(&taken), uploaded(&uploads[0]));
        assert_eq!(carol.wallet().addresses_issued(), issued);
        assert!(storage.saved().await.upload_pending().is_none());
        // Taken: never uploaded again.
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let next = service.uploads.lock().unwrap().last().cloned().unwrap();
        assert!(
            uploaded(&next)
                .iter()
                .all(|a| !uploaded(&taken).contains(a))
        );
        assert_eq!(carol.wallet().addresses_issued(), issued + 4);
    }

    /// A batch refused for one X account is never uploaded for another:
    /// the other account's key would sign addresses senders may already
    /// hold for the first, tying the two together. Its addresses stay
    /// issued, labelled for the account they were issued for, and the
    /// other account's top-up uploads fresh ones, labelled for it; each
    /// bundle is signed by its own account's key.
    #[tokio::test]
    async fn a_batch_built_for_one_account_is_never_uploaded_for_another() {
        let service = Service::new(account(4, None), 0);
        let (mut carol, storage) = flaky_at(&service).await;
        service.answer("/bundles", 503, serde_json::json!({ "error": "storage" }));
        assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
        let first = uploaded(&service.uploads.lock().unwrap()[0]);
        service.answers.lock().unwrap().clear();
        carol.top_up_bundles("dave", "8", 1).await.unwrap();
        let second = service.uploads.lock().unwrap().last().cloned().unwrap();
        assert!(uploaded(&second).iter().all(|a| !first.contains(a)));
        let key = |account: &str| carol.wallet().name_key(account).derive_pubkey();
        for bundle in &second.bundles {
            let request = names::open_bundle(&key("8"), &carol.network.id(), bundle).unwrap();
            PaymentRequest::parse(request, Chain::Local, carol.network.id()).unwrap();
        }
        let saved = storage.saved().await;
        let labelled = |addresses: &[Address]| saved.named_use(addresses);
        assert!(
            labelled(&first)
                .iter()
                .all(|l| *l == Some(("7", crate::NamedUse::Bundle)))
        );
        assert!(
            labelled(&uploaded(&second))
                .iter()
                .all(|l| *l == Some(("8", crate::NamedUse::Bundle)))
        );
        assert_ne!(key("7"), key("8"));
        assert!(matches!(
            carol.top_up_bundles("carol", "@7", 1).await,
            Err(Error::BadAccount)
        ));
    }

    /// A batch refused at one names service is never uploaded to another
    /// configured since: senders may already hold its addresses from the
    /// first. The other service is uploaded fresh addresses; the batch's
    /// stay issued and watched.
    #[tokio::test]
    async fn a_batch_built_for_one_service_is_never_uploaded_to_another() {
        let service = Service::new(account(4, None), 0);
        let (mut carol, _storage) = flaky_at(&service).await;
        service.answer("/bundles", 503, serde_json::json!({ "error": "storage" }));
        assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
        let first = uploaded(&service.uploads.lock().unwrap()[0]);
        assert_eq!(
            carol.wallet().upload_pending().unwrap().names,
            "http://names.test"
        );
        service.answers.lock().unwrap().clear();
        carol.network.names = Some("http://other.test/names".into());
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let second = service.uploads.lock().unwrap().last().cloned().unwrap();
        assert!(uploaded(&second).iter().all(|a| !first.contains(a)));
        assert!(first.iter().all(|a| owns(&carol, *a)));
        assert!(
            service
                .asked
                .lock()
                .unwrap()
                .last()
                .is_some_and(|url| url.starts_with("http://other.test/"))
        );
    }

    /// A names service whose origin is longer than a keyfile keeps is
    /// refused before anything is saved for it: no escrow is opened, and
    /// a top-up issues, saves and uploads nothing, so no keyfile is saved
    /// that the wallet would refuse to open.
    #[tokio::test]
    async fn a_names_origin_too_long_to_keep_saves_nothing() {
        let host = |len: usize| {
            let mut host = vec!["a".repeat(60); (len - 8) / 61].join(".");
            host.push('.');
            host.push_str(&"b".repeat(len - 8 - host.len()));
            format!("https://{host}")
        };
        let longest = host(crate::wallet::NAMES_ORIGIN_CHARS);
        assert_eq!(
            names::service_origin(&longest).as_deref(),
            Some(longest.as_str())
        );
        let too_long = host(crate::wallet::NAMES_ORIGIN_CHARS + 3);
        assert_eq!(
            names::service_origin(&too_long).as_deref(),
            Some(too_long.as_str())
        );
        let service = Service::new(account(4, None), 0);
        let (mut carol, storage) = flaky_at(&service).await;
        carol.network.names = Some(format!("{too_long}/names"));
        let status: names::Status = serde_json::from_value(serde_json::json!({
            "network": NetworkId::unbound().to_string(), "courier": "https://courier.test",
            "escrow_days": 14, "max_bundles": 4, "login": "login/x",
        }))
        .unwrap();
        assert!(matches!(
            carol.new_escrow("erin", &status, 0),
            Err(Error::MissingConfig(_))
        ));
        let issued = carol.wallet().addresses_issued();
        let result = carol.top_up_bundles("carol", "7", 1).await;
        assert!(matches!(result, Err(Error::MissingConfig(_))), "{result:?}");
        assert!(
            service.uploads.lock().unwrap().is_empty(),
            "nothing uploaded"
        );
        assert_eq!(carol.wallet().addresses_issued(), issued);
        assert!(carol.wallet().upload_pending().is_none());
        let saved = storage.saved().await;
        assert_eq!(saved.addresses_issued(), issued);
        assert!(saved.upload_pending().is_none());
        // The longest an origin can be is kept, and saved as a keyfile the
        // wallet opens again.
        carol.network.names = Some(format!("{longest}/names"));
        let escrow = carol.new_escrow("erin", &status, 0).unwrap();
        assert_eq!(escrow.names, longest);
    }

    /// A tip escrowed with one names service is handed to no other: with
    /// another configured, a refresh sends it nowhere (no call at all is
    /// made for it) and says so, the tip stays landing and listed as
    /// escrowed elsewhere, and configured again the service it was
    /// escrowed with is handed it.
    #[tokio::test]
    async fn an_escrow_is_handed_only_to_the_service_it_was_escrowed_with() {
        let service = Service::new(account(3, None), 0);
        let mut erin = wallet_at(&service).await;
        let gift =
            Gift::from_secret(erin.network(), &erin.wallet().escrow_secret("erin", 0)).unwrap();
        // The tip's coin as a sender hands it over, from a test payment.
        let proof = glass_core::testing::payment(&[(gift.address, Value(30))]).coin(0);
        assert!(erin.wallet.add_escrow(Escrow {
            handle: "erin".into(),
            epoch: 0,
            address: gift.address,
            courier: "https://courier.test".into(),
            names: "http://names.test".into(),
            tipped_at: None,
            expires_at: None,
            uploaded: false,
            state: EscrowState::Open,
            proof: Some(proof),
            sweep: None,
            refund: None,
        }));
        erin.network.names = Some("http://other.test/names".into());
        let asked = service.asked.lock().unwrap().len();
        let changes = erin.refresh_tips(Duration::ZERO, |_| async {}).await;
        assert!(
            matches!(&changes[..], [TipChange::OtherService { handle, escrowed, .. }]
                if handle == "erin" && escrowed == "http://names.test"),
            "{changes:?}"
        );
        assert_eq!(service.asked.lock().unwrap().len(), asked, "nothing sent");
        let escrow = &erin.wallet().escrows()[0];
        assert!(!escrow.uploaded && escrow.proof.is_some());
        assert!(matches!(
            erin.upload_escrow(0).await,
            Err(Error::NamesServiceChanged { configured: Some(c), .. }) if c == "http://other.test"
        ));
        assert_eq!(service.asked.lock().unwrap().len(), asked, "nothing sent");
        erin.network.names = None;
        assert!(
            erin.refresh_tips(Duration::ZERO, |_| async {})
                .await
                .is_empty()
        );
        // The same origin, however written, is the same service.
        erin.network.names = Some("HTTP://Names.test:80/names/".into());
        service.answer(
            "/escrow",
            200,
            serde_json::json!({ "address": "", "expires_at": 5_000_000, "new": true }),
        );
        let changes = erin.refresh_tips(Duration::ZERO, |_| async {}).await;
        assert!(
            matches!(&changes[..], [TipChange::Uploaded { handle, .. }] if handle == "erin"),
            "{changes:?}"
        );
        assert_eq!(service.asked("/escrow"), 1);
    }

    /// A batch the service refuses because an address in it is used
    /// already (`409 used`: say a registry restored from before its upload
    /// beside a newer `used.bin`) can never be taken: it is retired, its
    /// addresses kept issued and watched but never uploaded again, and fresh
    /// ones are uploaded in its place in the same call.
    #[tokio::test]
    async fn a_batch_refused_as_used_is_retired_for_fresh_addresses() {
        let service = Service::new(account(4, None), 0);
        let (mut carol, storage) = flaky_at(&service).await;
        service.answer("/bundles", 503, serde_json::json!({ "error": "storage" }));
        assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
        let refused = uploaded(&service.uploads.lock().unwrap()[0]);
        let issued = carol.wallet().addresses_issued();
        service.answers.lock().unwrap().clear();
        *service.used.lock().unwrap() = refused.clone();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let taken = service.uploads.lock().unwrap().last().cloned().unwrap();
        assert_eq!(uploaded(&taken).len(), 4);
        assert!(uploaded(&taken).iter().all(|a| !refused.contains(a)));
        assert_eq!(carol.wallet().addresses_issued(), issued + 4);
        assert!(refused.iter().all(|a| owns(&carol, *a)));
        let saved = storage.saved().await;
        assert_eq!(saved.addresses_issued(), issued + 4);
        assert!(saved.upload_pending().is_none());
        // Never named again.
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let uploads = service.uploads.lock().unwrap().clone();
        assert!(
            uploads[2..]
                .iter()
                .all(|u| uploaded(u).iter().all(|a| !refused.contains(a)))
        );
    }

    /// A pending batch is uploaded again only past the key's hint: where
    /// the hint has moved to one of its addresses (another copy uploaded
    /// them, or an upload whose answer was lost was taken), those up to it
    /// are never named again and the rest are, with fresh ones to make up
    /// the batch; where it moved to an address this wallet cannot read,
    /// none is.
    #[tokio::test]
    async fn a_pending_batch_is_uploaded_again_only_past_the_keys_hint() {
        for (moved_to, reused) in [(Some(1), 2), (Some(3), 0), (None, 0)] {
            let service = Service::new(account(4, None), 0);
            let mut carol = wallet_at(&service).await;
            let stranger = wallet_at(&service).await;
            service.answer("/bundles", 503, serde_json::json!({ "error": "storage" }));
            assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
            let refused = uploaded(&service.uploads.lock().unwrap()[0]);
            let first = carol.wallet().addresses_issued() - 4;
            let issued = carol.wallet().addresses_issued();
            let hint = match moved_to {
                Some(at) => names::Issued {
                    address: hex::encode(carol.wallet().address_at(first + at).to_bytes()),
                    hint: carol.wallet().payout_hint(first + at),
                    couriers: Vec::new(),
                },
                None => names::Issued {
                    address: hex::encode(stranger.wallet().address_at(30).to_bytes()),
                    hint: stranger.wallet().payout_hint(30),
                    couriers: Vec::new(),
                },
            };
            *service.account.lock().unwrap() = account(4, Some(hint.clone()));
            service.answers.lock().unwrap().clear();
            carol.top_up_bundles("carol", "7", 1).await.unwrap();
            let upload = service.uploads.lock().unwrap().last().cloned().unwrap();
            assert_eq!(upload.previous.as_deref(), Some(hint.address.as_str()));
            let addresses = uploaded(&upload);
            assert_eq!(addresses.len(), 4);
            assert_eq!(addresses[..reused], refused[4 - reused..], "{moved_to:?}");
            assert!(
                addresses[reused..].iter().all(|a| !refused.contains(a)),
                "{moved_to:?}"
            );
            assert_eq!(
                carol.wallet().addresses_issued(),
                issued + 4 - reused as u32,
                "{moved_to:?}"
            );
        }
    }

    /// A wallet on flaky storage, its keyfile saved, as `wallet_at` makes.
    async fn flaky_at(service: &Arc<Service>) -> (WalletService, Arc<Flaky>) {
        let made = wallet_at(service).await;
        let storage = Arc::new(Flaky::default());
        storage
            .inner
            .save(&made.wallet().to_keyfile())
            .await
            .unwrap();
        let mut wallet = WalletService::open(
            made.network.clone(),
            service.clone(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        wallet.set_clock(Box::new(|| 1_000_000));
        (wallet, storage)
    }

    #[tokio::test]
    async fn a_legacy_tip_batch_returns_only_the_existing_payment_ids() {
        let service = Service::new(account(3, None), 0);
        let (mut wallet, storage) = flaky_at(&service).await;
        let batch = [0x31; 16];
        let direct = Address([0x22; 32]);
        let recipients = vec![
            ("bea".into(), ConfirmedRoute::Escrow, Value(5)),
            (
                "kim".into(),
                ConfirmedRoute::Registered { address: direct },
                Value(5),
            ),
        ];
        let recorded = crate::history::TipBatch {
            id: batch,
            // Digest with one amount before the recipient count, produced
            // by the shared-amount encoding for these two routes.
            list: hex::decode("563008db6aa56105bdad77baf802836663e83fc26a284cba7d8a3c27b3559f41")
                .unwrap()
                .try_into()
                .unwrap(),
        };
        wallet.wallet.mint(Value(30)).unwrap();
        wallet
            .wallet
            .send_all(&[(Address([0x11; 32]), Value(5)), (direct, Value(5))])
            .unwrap();
        wallet.wallet.tip_transfer(0, "bea", Some(recorded));
        wallet.wallet.tip_transfer(1, "kim", Some(recorded));
        wallet.save_settled().await.unwrap();
        wallet.wallet = storage.saved().await;

        let calls = service.asked.lock().unwrap().len();
        let balance = wallet.balance();
        assert_eq!(wallet.tip_batch_ids(batch), [0, 1]);
        assert_eq!(
            wallet.tip_many(batch, recipients.clone()).await.unwrap(),
            [0, 1]
        );

        let mut changed_amount = recipients.clone();
        changed_amount[1].2 = Value(6);
        let mut changed_route = recipients.clone();
        changed_route[0].1 = ConfirmedRoute::Registered { address: direct };
        let mut changed_address = recipients.clone();
        changed_address[1].1 = ConfirmedRoute::Registered {
            address: Address([0x33; 32]),
        };
        let reversed = recipients.iter().cloned().rev().collect();
        let shortened = recipients[..1].to_vec();
        for changed in [
            changed_amount,
            changed_route,
            changed_address,
            reversed,
            shortened,
        ] {
            assert!(matches!(
                wallet.tip_many(batch, changed).await,
                Err(Error::BadTipBatch(
                    "this token already names another payment"
                ))
            ));
        }
        assert_eq!(wallet.history().len(), 2);
        assert_eq!(wallet.balance(), balance);
        assert_eq!(service.asked.lock().unwrap().len(), calls);
    }

    /// A hint taken up whose save failed and whose storage could not be
    /// read back is kept in memory, and saved by the next call before it
    /// reports anything: the retry, finding the hint taken up, does not
    /// end with the keyfile still lacking the addresses.
    #[tokio::test]
    async fn a_hint_kept_unread_is_saved_before_the_retry_succeeds() {
        let service = Service::new(account(3, None), 0);
        let mut carol = wallet_at(&service).await;
        let before = carol.wallet().to_keyfile();
        carol.top_up_bundles("carol", "7", 1).await.unwrap();
        let first = service.uploads.lock().unwrap()[0].clone();
        *service.account.lock().unwrap() = full(
            3,
            true,
            3,
            Some(names::Issued {
                address: hex::encode(uploaded(&first).last().unwrap().to_bytes()),
                hint: first.issued.clone().unwrap(),
                couriers: Vec::new(),
            }),
        );
        let storage = Arc::new(Flaky::default());
        storage.inner.save(&before).await.unwrap();
        let mut restored = WalletService::open(
            carol.network.clone(),
            service.clone(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        restored.set_clock(Box::new(|| 1_000_000));
        storage.set(true, true);
        assert!(restored.top_up_bundles("carol", "7", 1).await.is_err());
        storage.set(false, false);
        restored.top_up_bundles("carol", "7", 1).await.unwrap();
        let saved = storage.saved().await;
        assert_eq!(
            saved.addresses_issued(),
            restored.wallet().addresses_issued()
        );
        assert!(
            uploaded(&first)
                .iter()
                .all(|a| (0..saved.addresses_issued()).any(|i| saved.address_at(i) == *a))
        );
    }

    /// A first take's bundle whose save fails is not reported kept until
    /// it is saved: the retry saves it, and takes no second bundle.
    #[tokio::test]
    async fn a_bundle_kept_unsaved_is_saved_before_a_resolve_succeeds() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        let request = bundle_of(&dave, 5, "https://courier.test", &key);
        let named = hex::encode(key.derive_pubkey().to_bytes());
        service.answer(
            "/lookup",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named,
                "request": request, "last_resort": false, "name": "" }),
        );
        service.answer(
            "/key",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named, "name": "" }),
        );
        let (mut erin, storage) = flaky_at(&service).await;
        storage.set(true, false);
        assert!(erin.take_handle("dave", None).await.is_err());
        storage.set(false, false);
        assert!(matches!(
            erin.take_handle("dave", None).await.unwrap(),
            Resolved::Registered { .. }
        ));
        assert!(storage.saved().await.payee("dave").is_some());
        assert_eq!(service.asked("/lookup"), 1);
    }

    #[tokio::test]
    async fn a_shared_bundle_is_replaced_and_requires_fresh_confirmation() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        let bundles: Vec<String> = (0..8)
            .map(|index| bundle_of(&dave, index, "https://courier.test", &key))
            .collect();
        let request_at = |index: usize| bundles[index].clone();
        let shared = dave.wallet().address_at(5);
        let unique = dave.wallet().address_at(6);
        let named = hex::encode(key.derive_pubkey().to_bytes());
        let cached = TipPayee {
            handle: "dave".into(),
            user_id: "7".into(),
            key: named.clone(),
            request: request_at(5),
            last_resort: true,
        };
        let lookup = |user_id, index, last_resort| {
            serde_json::json!({ "handle": "dave", "user_id": user_id, "key": named,
                "request": request_at(index), "last_resort": last_resort })
        };
        service.answer(
            "/key",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named }),
        );
        let (mut erin, storage) = flaky_at(&service).await;
        erin.wallet.keep_payee(cached.clone());
        erin.persist().await.unwrap();
        erin.wallet = storage.saved().await;
        // Funded, so that the tips below get as far as taking a bundle.
        erin.wallet.mint(Value(30)).unwrap();

        let account = ConfirmedRoute::Account {
            user_id: "7".into(),
            key: key.derive_pubkey(),
        };
        // Shown, the account is named and no bundle is taken: the shared
        // one is never paid.
        assert_eq!(
            erin.resolve_handle("dave").await.unwrap(),
            Resolved::Named {
                handle: "dave".into(),
                user_id: "7".into(),
                key: key.derive_pubkey(),
                name: String::new(),
            }
        );
        assert_eq!(service.asked("/lookup"), 0);

        // No unique bundle left as the tip is paid: it is refused, and the
        // handle resolves to escrow from then on; the kept record stays
        // for a later replacement.
        service.answer("/lookup", 503, serde_json::json!({ "error": "exhausted" }));
        assert!(matches!(
            erin.tip(
                "dave",
                Value(5),
                Some(account.clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        assert_eq!(
            erin.resolve_handle("dave").await.unwrap(),
            Resolved::Exhausted {
                handle: "dave".into()
            }
        );
        assert_eq!(service.asked("/lookup"), 1, "the resolve asked nothing");
        // An old server still serving the shared request also falls back.
        service.answer("/lookup", 200, lookup("7", 5, true));
        assert_eq!(
            erin.take_handle("dave", None).await.unwrap(),
            Resolved::Exhausted {
                handle: "dave".into()
            }
        );
        service.answer("/lookup", 200, lookup("7", 5, false));
        assert_eq!(
            erin.take_handle("dave", None).await.unwrap(),
            Resolved::Exhausted {
                handle: "dave".into()
            }
        );
        assert_eq!(storage.saved().await.payee("dave"), Some(&cached));
        assert!(erin.wallet().escrows().is_empty());
        // A changed account between /key and /lookup cannot replace the pin.
        service.answer("/lookup", 200, lookup("8", 6, false));
        assert!(matches!(
            erin.take_handle("dave", None).await,
            Err(Error::NameKeyChanged { .. })
        ));
        assert_eq!(storage.saved().await.payee("dave"), Some(&cached));

        service.answer("/lookup", 200, lookup("7", 6, false));
        assert!(matches!(
            erin.tip(
                "dave",
                Value(5),
                Some(ConfirmedRoute::Registered { address: shared }),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        let saved = storage.saved().await;
        let payee = saved.payee("dave").unwrap();
        assert!(!payee.last_resort);
        assert_eq!(payee.request, request_at(6));
        assert!(matches!(
            erin.resolve_handle("dave").await.unwrap(),
            Resolved::Registered { kept: true, request, .. } if request.opening.address() == unique
        ));
        assert_eq!(service.asked("/lookup"), 5);
    }

    /// A registered handle this wallet keeps no bundle for is shown by its
    /// account and key alone: only a confirmed tip takes a bundle, once,
    /// and only of the account shown. Bundles run out at pay time: the tip
    /// is refused and the handle shows the escrow route.
    #[tokio::test]
    async fn a_bundle_is_taken_only_for_a_confirmed_tip_of_the_account_shown() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        let other = dave.wallet().name_key("8");
        let named = hex::encode(key.derive_pubkey().to_bytes());
        let renamed = hex::encode(other.derive_pubkey().to_bytes());
        let request = bundle_of(&dave, 5, "https://courier.test", &key);
        let others = bundle_of(&dave, 6, "https://courier.test", &other);
        let answer_key = |user_id: &str, key: &str| {
            service.answer(
                "/key",
                200,
                serde_json::json!({ "handle": "dave", "user_id": user_id, "key": key, "name": "Dave" }),
            )
        };
        let answer_lookup = |user_id: &str, key: &str, request: &str| {
            service.answer(
                "/lookup",
                200,
                serde_json::json!({ "handle": "dave", "user_id": user_id, "key": key,
                    "request": request, "last_resort": false, "name": "Dave" }),
            )
        };
        let shown = ConfirmedRoute::Account {
            user_id: "7".into(),
            key: key.derive_pubkey(),
        };
        let (mut erin, storage) = flaky_at(&service).await;
        // Funded, so that the tips below get as far as taking a bundle.
        erin.wallet.mint(Value(30)).unwrap();
        answer_key("7", &named);
        answer_lookup("7", &named, &request);
        assert!(matches!(
            erin.resolve_handle("@Dave").await.unwrap(),
            Resolved::Named { user_id, key: k, name, .. }
                if user_id == "7" && k == key.derive_pubkey() && name == "Dave"
        ));
        assert_eq!(service.asked("/lookup"), 0, "showing takes no bundle");

        // The handle names another account by the time the tip is paid:
        // refused before any bundle is taken.
        answer_key("8", &renamed);
        assert!(matches!(
            erin.tip(
                "dave",
                Value(5),
                Some(shown.clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        assert_eq!(service.asked("/lookup"), 0);
        // ... or between /key and /lookup: the bundle handed is not kept.
        answer_key("7", &named);
        answer_lookup("8", &renamed, &others);
        assert!(matches!(
            erin.tip(
                "dave",
                Value(5),
                Some(shown.clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        assert_eq!(service.asked("/lookup"), 1);
        assert!(erin.wallet().payee("dave").is_none());
        assert!(storage.saved().await.payee("dave").is_none());

        // Confirmed for the account shown: one bundle taken and kept.
        answer_lookup("7", &named, &request);
        assert!(matches!(
            erin.take_handle("dave", Some(&shown)).await.unwrap(),
            Resolved::Registered { kept: false, ref payee, .. } if payee.user_id == "7"
        ));
        assert_eq!(service.asked("/lookup"), 2);
        assert_eq!(
            storage.saved().await.payee("dave").unwrap().request,
            request
        );
        // Kept from then on, shown with its address, and taken no more.
        assert!(matches!(
            erin.resolve_handle("dave").await.unwrap(),
            Resolved::Registered { kept: true, .. }
        ));
        assert!(matches!(
            erin.take_handle("dave", Some(&shown)).await.unwrap(),
            Resolved::Registered { kept: true, .. }
        ));
        assert_eq!(service.asked("/lookup"), 2);

        // Another sender, whose take finds the bundles used up.
        let (mut fay, _) = flaky_at(&service).await;
        fay.wallet.mint(Value(30)).unwrap();
        assert!(matches!(
            fay.resolve_handle("dave").await.unwrap(),
            Resolved::Named { .. }
        ));
        service.answer("/lookup", 503, serde_json::json!({ "error": "exhausted" }));
        assert!(matches!(
            fay.tip(
                "dave",
                Value(5),
                Some(shown.clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        assert_eq!(
            fay.resolve_handle("dave").await.unwrap(),
            Resolved::Exhausted {
                handle: "dave".into()
            }
        );
        assert!(fay.wallet().payee("dave").is_none());
        // Refilled: a tip confirmed for escrow takes the new bundle, keeps
        // it, and is refused for the user to confirm the wallet.
        answer_lookup("7", &named, &request);
        assert!(matches!(
            fay.tip(
                "dave",
                Value(5),
                Some(ConfirmedRoute::Escrow),
                Duration::ZERO,
                |_| async {}
            )
            .await,
            Err(Error::TipRouteChanged { .. })
        ));
        assert!(matches!(
            fay.resolve_handle("dave").await.unwrap(),
            Resolved::Registered { kept: true, .. }
        ));
    }

    /// Bundles a take found used up are remembered only for
    /// [`EXHAUSTED_FOR_SECS`], only while `/key` names the same account and
    /// key, and not past [`WalletService::forget_handle`]: within that, a
    /// resolve shows the escrow route asking nothing of `/lookup`.
    #[tokio::test]
    async fn an_exhausted_handle_is_remembered_briefly_and_for_its_binding() {
        use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7").derive_pubkey();
        let other = dave.wallet().name_key("8").derive_pubkey();
        let answer_key = |user_id: &str, key: &PublicKey| {
            service.answer(
                "/key",
                200,
                serde_json::json!({ "handle": "dave", "user_id": user_id,
                    "key": hex::encode(key.to_bytes()) }),
            )
        };
        service.answer("/lookup", 503, serde_json::json!({ "error": "exhausted" }));
        let (mut erin, _) = flaky_at(&service).await;
        let start = 1_000_000;
        let now = Arc::new(AtomicU64::new(start));
        let clock = now.clone();
        erin.set_clock(Box::new(move || clock.load(SeqCst)));
        let exhausted = Resolved::Exhausted {
            handle: "dave".into(),
        };
        let named = |user_id: &str, key: PublicKey| Resolved::Named {
            handle: "dave".into(),
            user_id: user_id.into(),
            key,
            name: String::new(),
        };

        // Within the lifetime, for the same binding: escrow, nothing taken.
        answer_key("7", &key);
        assert_eq!(erin.take_handle("dave", None).await.unwrap(), exhausted);
        assert_eq!(service.asked("/lookup"), 1);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), exhausted);
        now.store(start + EXHAUSTED_FOR_SECS - 1, SeqCst);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), exhausted);
        assert_eq!(service.asked("/lookup"), 1, "a resolve takes nothing");

        // Past it, the account is shown again, and what was found is gone.
        now.store(start + EXHAUSTED_FOR_SECS, SeqCst);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("7", key));
        now.store(start, SeqCst);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("7", key));

        // Another account, or another key, drops it.
        assert_eq!(erin.take_handle("dave", None).await.unwrap(), exhausted);
        answer_key("8", &key);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("8", key));
        answer_key("7", &key);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("7", key));
        assert_eq!(erin.take_handle("dave", None).await.unwrap(), exhausted);
        answer_key("7", &other);
        assert_eq!(
            erin.resolve_handle("dave").await.unwrap(),
            named("7", other)
        );
        answer_key("7", &key);
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("7", key));

        // Forgetting the handle drops it too.
        assert_eq!(erin.take_handle("dave", None).await.unwrap(), exhausted);
        assert!(!erin.forget_handle("dave").await.unwrap());
        assert_eq!(erin.resolve_handle("dave").await.unwrap(), named("7", key));
        assert_eq!(service.asked("/lookup"), 4, "only takes asked /lookup");
    }

    /// A tip the balance cannot cover takes none of the handle's bundles:
    /// it is refused before `/lookup` is asked, as a list whose total the
    /// balance cannot cover is.
    #[tokio::test]
    async fn an_unpayable_tip_takes_no_bundle() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        let named = hex::encode(key.derive_pubkey().to_bytes());
        let request = bundle_of(&dave, 5, "https://courier.test", &key);
        service.answer(
            "/key",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named }),
        );
        service.answer(
            "/lookup",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named,
                "request": request, "last_resort": false }),
        );
        let shown = ConfirmedRoute::Account {
            user_id: "7".into(),
            key: key.derive_pubkey(),
        };
        let (mut erin, _) = flaky_at(&service).await;
        erin.wallet.mint(Value(5)).unwrap();
        for confirmed in [Some(shown.clone()), None] {
            assert!(matches!(
                erin.tip("dave", Value(6), confirmed, Duration::ZERO, |_| async {})
                    .await,
                Err(Error::Balance(BalanceError::InsufficientBalance))
            ));
        }
        assert!(matches!(
            erin.tip_many(
                [0x41; 16],
                vec![
                    ("dave".into(), shown.clone(), Value(3)),
                    ("fay".into(), shown.clone(), Value(3)),
                ],
            )
            .await,
            Err(Error::Balance(BalanceError::InsufficientBalance))
        ));
        assert_eq!(service.asked("/lookup"), 0);
        assert!(erin.wallet().payee("dave").is_none());
    }

    /// The couriers a recovery names are only those of bundles this
    /// wallet's own name key signed for this network: a courier named in
    /// another key's request, or in none, is never pulled from.
    #[tokio::test]
    async fn only_couriers_its_own_key_signed_are_recovered() {
        let service = Service::new(account(3, None), 0);
        let carol = wallet_at(&service).await;
        let stranger = wallet_at(&service).await;
        let at = |wallet: &WalletService, courier: &str| {
            bundle_of(wallet, 1, courier, &wallet.wallet().name_key("7"))
        };
        // A request of the wallet's own that its name key did not sign.
        let unsigned = names::bundle_request(&bundle_of(
            &carol,
            2,
            "https://unsigned.test",
            &carol.wallet().name_key("7"),
        ))
        .to_owned();
        let issued = names::Issued {
            address: String::new(),
            hint: String::new(),
            couriers: vec![
                at(&stranger, "https://elsewhere.test"),
                unsigned,
                at(&carol, "https://own.test"),
                at(&carol, "https://own.test"),
                "not a request".into(),
            ],
        };
        assert_eq!(carol.issued_couriers("7", &issued), ["https://own.test"]);
    }

    /// A bundle whose request is as long as a request can be, the name key's
    /// signature after it, is kept, saved and read back: the wallet's limit
    /// is the longest bundle a names service hands out.
    #[tokio::test]
    async fn the_longest_bundle_is_kept_and_reloaded() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        // The longest courier path whose request still encodes.
        let request = (1..600)
            .rev()
            .find_map(|n| {
                let courier = format!("https://courier.test/{}", "c".repeat(n));
                dave.wallet()
                    .request_at(Chain::Local, 5, Some(courier), None, None)
                    .ok()?
                    .encode()
                    .ok()
            })
            .unwrap();
        assert!(request.len() > 1_000, "{}", request.len());
        let bundle = names::sign_bundle(&key, &dave.network.id(), &request);
        assert!(bundle.len() > 1_024 && bundle.len() <= names::MAX_BUNDLE_BYTES);
        let named = hex::encode(key.derive_pubkey().to_bytes());
        service.answer(
            "/lookup",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named,
                "request": bundle, "last_resort": false, "name": "" }),
        );
        service.answer(
            "/key",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named, "name": "" }),
        );
        let (mut erin, storage) = flaky_at(&service).await;
        assert!(matches!(
            erin.take_handle("dave", None).await.unwrap(),
            Resolved::Registered { .. }
        ));
        let saved = storage.saved().await;
        assert_eq!(saved.payee("dave").unwrap().request, bundle);
        // One byte more is no bundle.
        let longer = format!("{bundle}0");
        assert!(names::open_bundle(&key.derive_pubkey(), &dave.network.id(), &longer).is_none());
    }

    /// The backup never gets ahead of the keyfile: a change whose save
    /// failed, storage unreadable, is not uploaded while it cannot be
    /// saved; once storage recovers the keyfile is saved first, then the
    /// backup uploaded.
    #[tokio::test]
    async fn a_change_not_saved_is_not_backed_up_ahead_of_the_keyfile() {
        let service = Service::new(account(3, None), 0);
        let (mut erin, storage) = flaky_at(&service).await;
        erin.network.backup = Some("https://courier.test".into());
        erin.backed_up = Some(ZERO_DIGEST);
        let uploads = format!(
            "/backup/{}",
            hex::encode(erin.wallet().backup_key().to_bytes())
        );
        let before = erin.wallet.clone();
        let issued = erin.wallet.addresses_issued() + 2;
        erin.wallet.issue_through(issued);
        storage.set(true, true);
        assert!(erin.persist_or_restore(before).await.is_err());
        storage.set(true, false);
        assert!(erin.back_up().await.is_err());
        assert_eq!(
            service.asked(&uploads),
            0,
            "nothing uploaded ahead of the keyfile"
        );
        storage.set(false, false);
        erin.back_up().await.unwrap();
        assert_eq!(storage.saved().await.addresses_issued(), issued + 1);
        assert_eq!(service.asked(&uploads), 1);
    }

    /// A change a failed save left unsaved is in the backup's content, so
    /// the next names or tips call, which saves it first
    /// ([`WalletService::save_settled`]), marks the backup due; so does a
    /// failed save that storage, read back, shows took the change after all.
    #[tokio::test]
    async fn a_change_saved_by_any_later_save_is_backed_up() {
        let service = Service::new(account(3, None), 0);
        let dave = wallet_at(&service).await;
        let key = dave.wallet().name_key("7");
        let request = bundle_of(&dave, 5, "https://courier.test", &key);
        let named = hex::encode(key.derive_pubkey().to_bytes());
        service.answer(
            "/lookup",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named,
                "request": request, "last_resort": false, "name": "" }),
        );
        service.answer(
            "/key",
            200,
            serde_json::json!({ "handle": "dave", "user_id": "7", "key": named, "name": "" }),
        );
        let (mut erin, storage) = flaky_at(&service).await;
        erin.backup_due = false;
        storage.set(true, false);
        assert!(erin.take_handle("dave", None).await.is_err());
        storage.set(false, false);
        erin.save_settled().await.unwrap();
        assert!(storage.saved().await.payee("dave").is_some());
        assert!(erin.backup_due, "the payee binding it saved is backed up");
        // A save reported failed whose keyfile storage holds all the same.
        erin.backup_due = false;
        let before = erin.wallet.clone();
        erin.wallet
            .issue_through(erin.wallet.addresses_issued() + 2);
        storage.fail_after_write(true);
        assert!(erin.persist_or_restore(before).await.is_err());
        storage.fail_after_write(false);
        assert_eq!(
            storage.saved().await.addresses_issued(),
            erin.wallet().addresses_issued()
        );
        assert!(erin.backup_due, "what storage holds is backed up");
    }

    /// A batch of bundles that cannot be encoded (a courier too long for a
    /// request) is refused before its addresses are issued: however often
    /// it is tried, nothing is saved and nothing uploaded.
    #[tokio::test]
    async fn a_top_up_that_cannot_encode_its_bundles_issues_nothing() {
        let service = Service::new(account(3, None), 0);
        let (mut carol, storage) = flaky_at(&service).await;
        carol
            .set_courier(Some(format!("https://{}.test", "c".repeat(4096))))
            .unwrap();
        let issued = carol.wallet().addresses_issued();
        for _ in 0..2 {
            assert!(carol.top_up_bundles("carol", "7", 1).await.is_err());
        }
        assert_eq!(carol.wallet().addresses_issued(), issued);
        assert_eq!(storage.saved().await.addresses_issued(), issued);
        assert!(service.uploads.lock().unwrap().is_empty());
    }

    /// A claim whose request cannot be encoded (the service's courier too
    /// long for one) is refused before its address is issued.
    #[tokio::test]
    async fn a_claim_that_cannot_encode_its_request_issues_nothing() {
        let service = Service::new(account(3, None), 0);
        service.answer(
            "/status",
            200,
            serde_json::json!({ "network": NetworkId::unbound().to_string(), "courier": format!("https://{}.test", "c".repeat(4096)),
                "escrow_days": 14, "max_bundles": 3, "login": "login/x" }),
        );
        service.answer(
            "/tips",
            200,
            serde_json::json!({ "tips": [{ "escrow": "00".repeat(32), "amount": 5,
                "tipped_at": 1, "expires_at": 2_000_000, "state": "waiting", "payout": null }],
                "next": null }),
        );
        let (mut carol, storage) = flaky_at(&service).await;
        let issued = carol.wallet().addresses_issued();
        for _ in 0..2 {
            assert!(carol.claim_tips("carol", "7").await.is_err());
        }
        assert_eq!(carol.wallet().addresses_issued(), issued);
        assert_eq!(storage.saved().await.addresses_issued(), issued);
        assert_eq!(service.asked("/claim"), 0);
    }

    /// Claims the service refuses outright (here `409 claimed`, each)
    /// share one address in a call: a claim refused so leaves its address to
    /// the next, so refusals cost one address a call however many tips are
    /// listed; an accepted claim's address is its own.
    #[tokio::test]
    async fn claims_refused_in_one_call_share_one_address() {
        let service = Service::new(account(3, None), 0);
        service.answer(
            "/status",
            200,
            serde_json::json!({ "network": NetworkId::unbound().to_string(), "courier": "https://names-courier.test",
                "escrow_days": 14, "max_bundles": 3, "login": "login/x" }),
        );
        let waiting = |n: u8| {
            serde_json::json!({ "escrow": format!("{n:02x}").repeat(32), "amount": 5,
                "tipped_at": 1, "expires_at": 2_000_000, "state": "waiting", "payout": null })
        };
        service.answer(
            "/tips",
            200,
            serde_json::json!({ "tips": [waiting(1), waiting(2), waiting(3)], "next": null }),
        );
        service.answer("/claim", 409, serde_json::json!({ "error": "claimed" }));
        let (mut carol, storage) = flaky_at(&service).await;
        let issued = carol.wallet().addresses_issued();
        let claims = carol.claim_tips("carol", "7").await.unwrap();
        assert_eq!(claims.attempts.len(), 3);
        assert!(claims.attempts.iter().all(|a| a.result.is_err()));
        assert!(
            claims
                .attempts
                .iter()
                .all(|a| a.address == carol.wallet().address_at(issued))
        );
        assert_eq!(carol.wallet().addresses_issued(), issued + 1);
        assert_eq!(storage.saved().await.addresses_issued(), issued + 1);
        // Accepted, each claim names an address of its own.
        service.answer("/claim", 200, serde_json::json!({ "amount": 5 }));
        let claims = carol.claim_tips("carol", "7").await.unwrap();
        let addresses: Vec<Address> = claims.attempts.iter().map(|a| a.address).collect();
        assert!(claims.attempts.iter().all(|a| a.result.is_ok()));
        assert_eq!(
            addresses,
            (issued + 1..issued + 4)
                .map(|i| carol.wallet().address_at(i))
                .collect::<Vec<_>>()
        );
        // Each claim's address is kept, saved, as the account's claim's.
        let saved = storage.saved().await;
        assert!(
            saved
                .named_use(&addresses)
                .iter()
                .all(|l| *l == Some(("7", crate::NamedUse::Claim)))
        );
    }

    /// A claim whose outcome is not known — its answer lost, or a refusal
    /// the service may give after it recorded the claim (`502 failed`, `503
    /// storage`, any other 5xx) — may yet be swept to its address, so the
    /// next claim never names that address again: each takes a fresh one.
    #[tokio::test]
    async fn a_claim_that_may_have_been_taken_leaves_its_address_to_no_other() {
        for unknown in [
            None,
            Some((502, "failed")),
            Some((503, "storage")),
            Some((500, "")),
        ] {
            let service = Service::new(account(3, None), 0);
            service.answer(
                "/status",
                200,
                serde_json::json!({ "network": NetworkId::unbound().to_string(), "courier": "https://names-courier.test",
                    "escrow_days": 14, "max_bundles": 3, "login": "login/x" }),
            );
            let waiting = |n: u8| {
                serde_json::json!({ "escrow": format!("{n:02x}").repeat(32), "amount": 5,
                    "tipped_at": 1, "expires_at": 2_000_000, "state": "waiting", "payout": null })
            };
            service.answer(
                "/tips",
                200,
                serde_json::json!({ "tips": [waiting(1), waiting(2), waiting(3)], "next": null }),
            );
            match unknown {
                None => service.lost.lock().unwrap().push("/claim".into()),
                Some((status, error)) => {
                    service.answer("/claim", status, serde_json::json!({ "error": error }))
                }
            }
            let (mut carol, storage) = flaky_at(&service).await;
            let issued = carol.wallet().addresses_issued();
            let claims = carol.claim_tips("carol", "7").await.unwrap();
            assert_eq!(service.asked("/claim"), 3, "{unknown:?}");
            let addresses: Vec<Address> = claims.attempts.iter().map(|a| a.address).collect();
            assert_eq!(
                addresses,
                (issued..issued + 3)
                    .map(|i| carol.wallet().address_at(i))
                    .collect::<Vec<_>>(),
                "{unknown:?}"
            );
            assert_eq!(storage.saved().await.addresses_issued(), issued + 3);
        }
    }

    /// A refusal for the key (`403 key`) that comes from the upload, or
    /// from the account read again after `409 issued`, waits for the hint
    /// as one from the first read does.
    #[tokio::test]
    async fn every_refusal_of_a_top_up_waits_for_the_hint() {
        let refused = |r: &Result<names::Account, Error>| {
            matches!(
                r,
                Err(Error::Names(names::ClientError::Refused {
                    status: 403,
                    ..
                }))
            )
        };
        for after_issued in [false, true] {
            let service = Service::new(account(3, None), u32::from(after_issued));
            let mut carol = wallet_at(&service).await;
            *service.issued.lock().unwrap() = None;
            if after_issued {
                // The upload is refused `409 issued`, and the account read
                // again then refused for the key.
                *service.move_on_refusal.lock().unwrap() = true;
            } else {
                service.answer("/bundles", 403, serde_json::json!({ "error": "key" }));
            }
            let result = carol.top_up_bundles("carol", "7", 1).await;
            assert!(!refused(&result), "{result:?}");
            *service.issued.lock().unwrap() = Some(serde_json::json!({ "issued": null }));
            *service.refuse.lock().unwrap() = u32::from(after_issued);
            *service.moved.lock().unwrap() = false;
            assert!(refused(&carol.top_up_bundles("carol", "7", 1).await));
            assert!(service.asked("/issued") >= 2);
        }
    }

    /// A tip taken back with no courier of the wallet's own goes through
    /// the escrow's courier, which its record names: a take-back is never
    /// refused for want of one, and one that cannot sweep yet issues no
    /// refund address.
    #[tokio::test]
    async fn a_take_back_needs_no_courier_of_the_wallets_own() {
        let service = Service::new(account(3, None), 0);
        let mut erin = wallet_at(&service).await;
        erin.set_courier(None).unwrap();
        let gift =
            Gift::from_secret(erin.network(), &erin.wallet().escrow_secret("erin", 0)).unwrap();
        assert!(erin.wallet.add_escrow(Escrow {
            handle: "erin".into(),
            epoch: 0,
            address: gift.address,
            courier: "https://courier.test".into(),
            names: "http://names.test".into(),
            tipped_at: None,
            expires_at: Some(0),
            uploaded: true,
            state: EscrowState::Open,
            proof: None,
            sweep: None,
            refund: None,
        }));
        let issued = erin.wallet().addresses_issued();
        for _ in 0..2 {
            let result = erin
                .take_back("erin", None, Duration::ZERO, |_| async {})
                .await;
            assert!(
                matches!(result, Err(Error::TipsLanding { .. })),
                "{result:?}"
            );
        }
        assert_eq!(erin.wallet().addresses_issued(), issued);
    }
}
