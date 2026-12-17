//! Where the wallet gets its proofs: one place that asks the proof services
//! for each kind of evidence, so that no caller chooses a service, and none
//! decides alone what a service's silence means.
//!
//! A wallet has a vRPC and may have an archive. Both serve the same proofs
//! over the same history; the vRPC within its retention, the archive over
//! all of it. Every proof is verified by the wallet, under a root the
//! validator attests, so which service a proof came from never matters to
//! whether it is believed. What matters is what to do when a service has no
//! usable answer, and that is decided here, once ([`Asked`]):
//!
//! - **Evidence** that passes the caller's checks is used, whichever service
//!   it is from.
//! - A service that has **none** (`404`) settles nothing while a more
//!   complete one is still to be asked. The archive's "none" is the last
//!   word; the vRPC's is only where no archive is configured.
//! - An answer the wallet **cannot use yet** — a proof under a root the
//!   validator has not attested, or roots no service chains — leaves the
//!   next service to be asked, and is what the caller is told if no service
//!   does better: the lookup is to be retried, not concluded.
//! - A service that is **out** (unreachable, or a server error) has said
//!   nothing. The next is asked; the outage is the caller's error only if
//!   nothing more complete answered after it.
//! - A **wrong** answer — one that does not decode, a proof that does not
//!   verify, a service on another consensus — takes nothing from what
//!   another service proves. The next is asked, and the wrong answer is the
//!   caller's error if no service has evidence: ahead of anything unusable
//!   or out, and in place of "none".
//!
//! Two things follow that a caller cannot be left to work out for itself.
//!
//! A **current root is only one the wallet can move onto**. Services lag one
//! another, and a wallet that took a root from the archive may be ahead of
//! its vRPC. So a root is offered ([`Proofs::tip`], the last page of
//! [`Proofs::range_page`]) only together with the chain from the root
//! the wallet holds ([`Extension`]): a service whose root is behind that one,
//! or on another history, has no usable answer, and the next is asked.
//!
//! **No evidence is not an answer.** Whether a sigil was published has three
//! outcomes, not two ([`Sought`]): found, not there, and unknown, when the
//! services that could say were out or could not be used yet. What may be
//! done without knowing differs by flow (sending the same signed sigil again
//! is safe, replacing it or dropping a coin is not), so the caller is made
//! to say. Where the outcome reaches a caller as an error, [`inconclusive`]
//! tells the same thing.
//!
//! [`Proofs`] keeps its clients to itself: the wallet's flows name what they
//! need ([`Proofs::tip`], [`Proofs::consistency`], [`Proofs::range`],
//! [`Proofs::publication`], [`Proofs::candidate_expiry`]) and get it
//! verified, with the root it stands under attested.

use std::num::NonZeroU32;

use super::{CandidateExpiry, Error, LocatedPublication, Source, is_txid};
use crate::archive::ArchiveClient;
use crate::rpc::{self, BoundedConsistency, ClientError};
use crate::validator::{AttestError, ValidatorClient};
use crate::vrpc::VrpcClient;
use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::claim::sigil::list::Entry;
use shielded_csv_core::hash::Digest;
use shielded_csv_core::ledger::{
    BlockCommitment, HistoricalNonInclusion, LedgerRef, SigilInclusion, StateRoot,
    accumulator::{AppendOnlyAccumulator, History, HistoryExtension, WindowSighting},
};
use shielded_csv_core::parameters::{Consensus, EXCLUSION_TILES};
use shielded_csv_core::relations::landing::Landing;
use shielded_csv_core::validator::{AttestedResponse, AttestedRoot, SignedRoot};
use shielded_csv_core::vrpc::{
    CandidateExpiryResponse, InclusionResponse, InclusionStart, LandingResponse, ListResponse,
    NonInclusionResponse, RangeNonInclusionResponse, SightingResponse,
};

/// A root the wallet can move onto: one a service has now, attested by the
/// validator, with the chain to it from the root the wallet holds.
pub(super) struct Extension {
    /// The root, attested.
    pub(super) tip: AttestedRoot,
    /// How `tip` stands to the root held.
    pub(super) onto: Onto,
}

/// How a root stands to the one a wallet holds.
pub(super) enum Onto {
    /// It is the root held.
    Held,
    /// It extends the root held by `proof`, verified as
    /// [`Proofs::consistency`]'s is, which `via` served.
    Extends {
        proof: HistoryExtension,
        via: Source,
    },
    /// The root held extends it by `proof`, verified as
    /// [`Proofs::consistency`]'s is, which `via` served: the end of a full
    /// page of a lifetime range ([`Proofs::range_page`]) can be behind the
    /// root held. Never a current root to move onto ([`Extension`]).
    Within {
        proof: HistoryExtension,
        via: Source,
    },
}

impl Onto {
    /// The blocks the root is past the one held, `held`, to the root `tip`,
    /// none if it is behind; an error, `invalid`, if the proof shows no
    /// extension.
    fn blocks(
        &self,
        held: &StateRoot,
        tip: &StateRoot,
        invalid: &'static str,
    ) -> Result<u64, Error> {
        match self {
            Self::Held => Ok(0),
            Self::Extends { proof, .. } => {
                History::verified_extension(&tip.digest(), &held.digest(), proof)
                    .ok_or(Error::InvalidProof(invalid))
            }
            Self::Within { proof, .. } => {
                History::verified_extension(&held.digest(), &tip.digest(), proof)
                    .map(|_| 0)
                    .ok_or(Error::InvalidProof(invalid))
            }
        }
    }
}

/// A range non-inclusion proof from a root to an attested one, verified
/// ([`Proofs::ranges_to_tips`], [`Proofs::range_to`]).
pub(super) struct VerifiedRange {
    pub(super) range: RangeNonInclusionResponse,
    /// The root the range ends at, attested.
    pub(super) attested: AttestedRoot,
    pub(super) via: Source,
    /// How many blocks past the anchor's the range reaches.
    pub(super) blocks: u64,
}

impl VerifiedRange {
    /// `range` if it proves `nullifier` absent from `anchor` to the
    /// attested root, over windows of `uniqueness_window`.
    fn verified(
        range: RangeNonInclusionResponse,
        attested: AttestedRoot,
        via: Source,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        uniqueness_window: u32,
    ) -> Result<Self, Error> {
        if range.root != attested.root() || !range.verify(nullifier, anchor, uniqueness_window) {
            return Err(Error::InvalidProof(
                "a range non-inclusion proof does not verify under its attested root",
            ));
        }
        let blocks = range.range.tip_ordinal().map_or(0, |tip| {
            tip.saturating_sub(range.range.anchor_block.ordinal)
        });
        Ok(Self {
            range,
            attested,
            via,
            blocks,
        })
    }
}

/// A page of a lifetime range ([`Proofs::range_page`]), verified under its
/// attested root.
pub(super) struct RangePage {
    pub(super) range: RangeNonInclusionResponse,
    /// The root the page ends at, attested.
    pub(super) attested: AttestedRoot,
    /// How the root stands to the root held, verified. The last page, one
    /// with fewer tiles than asked for, ends at a service's tip, which is
    /// the root held or extends it. A full page, after which the range
    /// goes on from where it ends, may also end behind the root held
    /// ([`Onto::Within`]).
    pub(super) onto: Onto,
    /// Whether this is the last page.
    pub(super) last: bool,
    pub(super) via: Source,
}

/// Where a sigil landed ([`Proofs::locate`]).
pub(super) struct Located {
    /// The published sigil's record in its block's sigil tree, the block
    /// the newest of its ledger.
    pub(super) inclusion: SigilInclusion,
    /// The segment after the sigil's entry in its block.
    pub(super) rest: Digest,
    /// The ledger the block is the newest of, attested.
    pub(super) attested: AttestedRoot,
}

impl Located {
    /// The landing for a prepare statement whose excluded anchor `prefix`
    /// extends to the attested ledger ([`Landing`]).
    pub(super) fn landing(&self, prefix: HistoryExtension) -> Landing {
        Landing::new(self.inclusion.clone(), self.rest, prefix)
    }
}

/// A nullifier's list through the block holding the first entry a watcher
/// seeks ([`Proofs::listed`]).
pub(super) struct WatchList {
    /// The nullifier's list from the first block searched.
    list: ListResponse,
    /// The block holding the entry, the newest of its ledger.
    block: BlockCommitment,
    /// The block's window leaf for the nullifier.
    sighting: WindowSighting,
    /// The ledger the block is the newest of, attested.
    attested: AttestedRoot,
}

impl WatchList {
    /// The list through the block, its tip that block's window leaf under
    /// the attested ledger: what [`ListResponse::verify`] then links is on
    /// the ledger the validator signed.
    pub(super) fn attested_list(&self) -> ListResponse {
        ListResponse {
            nullifier: self.list.nullifier,
            blocks: (self.list.blocks.iter())
                .take_while(|b| b.ordinal <= self.block.ordinal)
                .cloned()
                .collect(),
            tip: HistoricalNonInclusion {
                block: self.block.clone(),
                smt_proof: self.sighting.clone(),
            },
            root: self.attested.root(),
        }
    }
}

/// What a lookup for one thing found.
pub(super) enum Sought<T> {
    /// Evidence, verified.
    Found(T),
    /// The most complete service asked has none.
    None,
    /// No service settled it: the ones that could were out, or their
    /// answers cannot be used yet. The error says which.
    Unknown(Error),
}

impl<T> Sought<T> {
    /// For a caller that can do nothing without knowing: not knowing is its
    /// error.
    pub(super) fn settled(self) -> Result<Option<T>, Error> {
        match self {
            Self::Found(found) => Ok(Some(found)),
            Self::None => Ok(None),
            Self::Unknown(e) => Err(e),
        }
    }
}

/// What a service's current root is to the root a wallet holds.
enum Reach {
    Extends(Extension),
    /// Further ahead than the caller's bound.
    TooFar,
}

/// The proof services, and the validator that attests the roots their
/// proofs verify under.
pub(super) struct Proofs {
    vrpc: VrpcClient,
    archive: Option<ArchiveClient>,
    validator: ValidatorClient,
}

/// One proof service, asked the same questions whichever it is.
#[derive(Clone, Copy)]
pub(super) enum Service<'a> {
    Vrpc(&'a VrpcClient),
    Archive(&'a ArchiveClient),
}

impl Service<'_> {
    fn source(self) -> Source {
        match self {
            Self::Vrpc(_) => Source::Vrpc,
            Self::Archive(_) => Source::Archive,
        }
    }

    async fn inclusion_from(
        self,
        nullifier: &Nullifier,
        start: InclusionStart,
    ) -> Result<Option<AttestedResponse<InclusionResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.inclusion_from(nullifier, start).await,
            Self::Archive(archive) => archive.inclusion_from(nullifier, start).await,
        }
    }

    async fn candidate_expiry(
        self,
        nullifier: &Nullifier,
        end: &StateRoot,
    ) -> Result<Option<AttestedResponse<CandidateExpiryResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.candidate_expiry(nullifier, end).await,
            Self::Archive(archive) => archive.candidate_expiry(nullifier, end).await,
        }
    }

    async fn range_non_inclusion(
        self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        max_tiles: Option<NonZeroU32>,
    ) -> Result<Option<AttestedResponse<RangeNonInclusionResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.range_non_inclusion(nullifier, anchor, max_tiles).await,
            Self::Archive(archive) => {
                archive
                    .range_non_inclusion(nullifier, anchor, max_tiles)
                    .await
            }
        }
    }

    async fn range_non_inclusion_as_of(
        self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Result<Option<AttestedResponse<RangeNonInclusionResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.range_non_inclusion_as_of(nullifier, anchor, end).await,
            Self::Archive(archive) => {
                archive
                    .range_non_inclusion_as_of(nullifier, anchor, end)
                    .await
            }
        }
    }

    async fn root_consistency_between(
        self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Result<Option<HistoryExtension>, ClientError> {
        let response = match self {
            Self::Vrpc(vrpc) => vrpc.root_consistency_between(from, to).await,
            Self::Archive(archive) => archive.root_consistency_between(from, to).await,
        }?;
        Ok(response.map(|response| response.proof))
    }

    async fn root_consistency_within(
        self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<BoundedConsistency, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.root_consistency_within(from, to, max_leaves).await,
            Self::Archive(archive) => archive.root_consistency_within(from, to, max_leaves).await,
        }
    }

    async fn publication_at(
        self,
        nullifier: &Nullifier,
        root: Option<&StateRoot>,
    ) -> Result<Option<rpc::PublicationLocation>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.publication_at(nullifier, root).await,
            Self::Archive(archive) => archive.publication_at(nullifier, root).await,
        }
    }

    async fn publications_at(
        self,
        root: &StateRoot,
    ) -> Result<Option<rpc::BlockPublications>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.publications_at(root).await,
            Self::Archive(archive) => archive.publications_at(root).await,
        }
    }

    async fn list(
        self,
        nullifier: &Nullifier,
        first: u64,
    ) -> Result<Option<ListResponse>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.list(nullifier, first).await,
            Self::Archive(archive) => archive.list(nullifier, first).await,
        }
    }

    async fn landing(
        self,
        nullifier: &Nullifier,
        entry: &Entry,
        after: &StateRoot,
    ) -> Result<Option<AttestedResponse<LandingResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.landing(nullifier, entry, after).await,
            Self::Archive(archive) => archive.landing(nullifier, entry, after).await,
        }
    }

    async fn window_sighting(
        self,
        nullifier: &Nullifier,
        ordinal: u64,
        end: &StateRoot,
    ) -> Result<Option<AttestedResponse<SightingResponse>>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => vrpc.window_sighting(nullifier, ordinal, end).await,
            Self::Archive(archive) => archive.window_sighting(nullifier, ordinal, end).await,
        }
    }

    /// The service's current root with the attestation it relays, in a
    /// response no longer for a longer history: the vRPC's probe of its
    /// window, the archive's tip route.
    async fn tip(self) -> Result<Option<(StateRoot, Option<SignedRoot>)>, ClientError> {
        match self {
            Self::Vrpc(vrpc) => {
                let probe = vrpc.non_inclusion(&Nullifier::RESERVED).await?;
                Ok(Some((probe.response.root, probe.attestation)))
            }
            Self::Archive(archive) => Ok(archive
                .tip()
                .await?
                .map(|tip| (tip.response.root, tip.attestation))),
        }
    }
}

/// Whether a proof service failed to answer at all (unreachable, or a
/// server error), as opposed to answering something wrong.
fn unavailable(error: &ClientError) -> bool {
    matches!(error, ClientError::Http(_) | ClientError::Status(500..=599))
}

/// Whether `error` is a proof service or the validator being out
/// ([`unavailable`]): no evidence either way, and worth a retry.
pub(super) fn is_out(error: &Error) -> bool {
    matches!(error, Error::Rpc(out) if unavailable(out))
}

/// Whether `error` is a lookup that settled nothing ([`Sought::Unknown`]):
/// the services were out ([`is_out`]), or what they had cannot be used yet
/// ([`Error::Unattested`], [`Error::Pruned`]). Never a proof that failed to
/// verify.
pub(super) fn inconclusive(error: &Error) -> bool {
    is_out(error) || matches!(error, Error::Unattested | Error::Pruned(_))
}

impl Proofs {
    pub(super) fn new(
        vrpc: VrpcClient,
        archive: Option<ArchiveClient>,
        validator: ValidatorClient,
    ) -> Self {
        Self {
            vrpc,
            archive,
            validator,
        }
    }

    /// The services in the order they are asked: the vRPC, then the archive
    /// if there is one.
    fn services(&self) -> impl Iterator<Item = Service<'_>> {
        std::iter::once(Service::Vrpc(&self.vrpc))
            .chain(self.archive.as_ref().map(Service::Archive))
    }

    /// The validator's attestation of `root`: the signature a service
    /// relayed beside its proof if it is one, else the validator's own
    /// answer.
    async fn attested(
        &self,
        root: &StateRoot,
        relayed: Option<&SignedRoot>,
    ) -> Result<AttestedRoot, Error> {
        Ok(self.validator.attest_relayed(root, relayed).await?)
    }

    /// The validator's own attestation of `root`, which no service relayed.
    pub(super) async fn attest(&self, root: &StateRoot) -> Result<AttestedRoot, Error> {
        self.attested(root, None).await
    }

    /// The vRPC's own tip probe, unattested, for creating an account: there
    /// is no root held yet for a tip to extend, and a vRPC that does not
    /// answer leaves the account to be created offline.
    pub(super) async fn vrpc_tip(
        &self,
    ) -> Result<AttestedResponse<NonInclusionResponse>, ClientError> {
        self.vrpc.non_inclusion(&Nullifier::RESERVED).await
    }

    /// The attestation of [`Self::vrpc_tip`]'s answer, keeping the
    /// validator's own error for the caller to tell apart.
    pub(super) async fn attest_vrpc_tip(
        &self,
        probe: &AttestedResponse<NonInclusionResponse>,
    ) -> Result<AttestedRoot, AttestError> {
        self.validator
            .attest_relayed(&probe.response.root, probe.attestation.as_ref())
            .await
    }

    /// A current root of the ledger that is `held` or extends it, attested
    /// by the validator, with the chain from `held`: the vRPC's tip, or the
    /// archive's when the vRPC is out, ahead of the validator, or behind
    /// `held`.
    pub(super) async fn tip(&self, held: &StateRoot) -> Result<Extension, Error> {
        match self.tip_reached(held, None).await? {
            Reach::Extends(extension) => Ok(extension),
            Reach::TooFar => unreachable!("no bound was given"),
        }
    }

    /// Greatest verified age across proof services, capped at the expiry threshold.
    pub(super) async fn age_up_to(&self, held: &StateRoot, limit: u64) -> Result<u64, Error> {
        let mut asked = Asked::default();
        let mut oldest = None;
        for service in self.services() {
            let reach = self.tip_from(service, held, Some(limit)).await;
            if let Some(reach) = asked.answer(reach) {
                let age = match reach {
                    Reach::TooFar => return Ok(limit),
                    Reach::Extends(extension) => extension.onto.blocks(
                        held,
                        &extension.tip.root(),
                        "invalid publication tip consistency proof",
                    )?,
                };
                if age >= limit {
                    return Ok(limit);
                }
                oldest = Some(age.max(oldest.unwrap_or(0)));
            }
        }
        if let Some(age) = oldest {
            return Ok(age);
        }
        asked.none()?;
        Ok(0)
    }

    async fn tip_reached(&self, held: &StateRoot, max: Option<u64>) -> Result<Reach, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let reach = self.tip_from(service, held, max).await;
            if let Some(reach) = asked.answer(reach) {
                return Ok(reach);
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service names a current root that extends the one this wallet holds",
        ))
    }

    async fn tip_from(
        &self,
        service: Service<'_>,
        held: &StateRoot,
        max: Option<u64>,
    ) -> Result<Option<Reach>, Error> {
        let Some((root, relayed)) = service.tip().await? else {
            return Ok(None);
        };
        let tip = self.attested(&root, relayed.as_ref()).await?;
        self.reach(held, tip, max).await.map(Some)
    }

    /// The chain from `held` to the attested root `tip`, from whichever
    /// service has it. None having it is [`Error::Pruned`]: `tip` is behind
    /// `held` or not on its history, and so not a root to offer.
    async fn reach(
        &self,
        held: &StateRoot,
        tip: AttestedRoot,
        max: Option<u64>,
    ) -> Result<Reach, Error> {
        let onto = if tip.root() == *held {
            Onto::Held
        } else {
            let (proof, via) = if let Some(max) = max {
                match self.consistency_within(held, &tip.root(), max).await? {
                    Some(chain) => chain,
                    None => return Ok(Reach::TooFar),
                }
            } else {
                self.consistency(held, &tip.root()).await?
            };
            Onto::Extends { proof, via }
        };
        Ok(Reach::Extends(Extension { tip, onto }))
    }

    /// A root-consistency proof from root `from` to root `to`, addressed by
    /// the roots themselves, and which service it is from. Verified here,
    /// on each service's answer: a proof that does not connect the two
    /// roots costs that service's answer alone, and is the error only if no
    /// service has one that does.
    pub(super) async fn consistency(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Result<(HistoryExtension, Source), Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let proof = service
                .root_consistency_between(from, to)
                .await
                .map_err(Error::from)
                .and_then(|proof| match proof {
                    Some(proof) => connecting(from, to, &proof).map(|_| Some(proof)),
                    None => Ok(None),
                });
            if let Some(proof) = asked.answer(proof) {
                return Ok((proof, service.source()));
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service has both roots in its history, in that order; a vRPC keeps recent \
             roots only, an archive all of them",
        ))
    }

    /// [`Self::consistency`] if the roots are at most `max_leaves` blocks
    /// apart, and `None` if they are further: the services refuse a longer
    /// proof rather than send it. A proof carries a hash for every block
    /// between its roots, so one to a root far past a limit the caller is
    /// about to apply could outgrow what a response may hold, and would fail
    /// the caller instead of answering it. A service's refusal is passed
    /// over like its having none: another may hold a proof within the bound.
    /// The refusal is the answer if none does, including when the service
    /// asked after it is out. Each proof is verified as
    /// [`Self::consistency`]'s is. One that verifies and spans more than
    /// `max_leaves` blocks, which a service should have refused, shows the
    /// roots are that far apart, and is read as the refusal.
    pub(super) async fn consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<Option<(HistoryExtension, Source)>, Error> {
        let mut asked = Asked::default();
        let mut too_far = false;
        for service in self.services() {
            let proof = match service.root_consistency_within(from, to, max_leaves).await {
                Ok(BoundedConsistency::Proof(proof)) => match connecting(from, to, &proof) {
                    Ok(gap) if gap > max_leaves => return Ok(None),
                    Ok(_) => Ok(Some(proof)),
                    Err(e) => Err(e),
                },
                Ok(BoundedConsistency::Unknown) => Ok(None),
                Ok(BoundedConsistency::TooFar) => {
                    too_far = true;
                    Ok(None)
                }
                Err(e) => Err(e.into()),
            };
            if let Some(proof) = asked.answer(proof) {
                return Ok(Some((proof, service.source())));
            }
        }
        match asked.none() {
            Ok(()) if too_far => Ok(None),
            Err(e) if too_far && is_out(&e) => Ok(None),
            Ok(()) => Err(Error::Pruned(
                "no proof service has both roots in its history, in that order",
            )),
            Err(e) => Err(e),
        }
    }

    /// The range non-inclusion proofs for `nullifier` from the root `anchor`
    /// to each service's tip, each verified under that tip attested, with
    /// how many blocks past the anchor it reaches; furthest first.
    /// Services lag one another, and the first range to be had may end
    /// short of what the caller has to show, at a root that is already old,
    /// or at one the publisher has not reached; so every service is asked,
    /// and the caller chooses. That is for the caller that signs at the root
    /// it picks, not for one any root serves. A range is verified before it
    /// is ranked, so one that is longer and proves nothing cannot displace
    /// one that verifies; a service's bad answer costs that service's range
    /// alone, and is the error only if no service has a good one.
    pub(super) async fn ranges_to_tips(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        uniqueness_window: u32,
    ) -> Result<Vec<VerifiedRange>, Error> {
        let mut asked = Asked::default();
        let mut ranges: Vec<VerifiedRange> = Vec::new();
        for service in self.services() {
            let range = self
                .range_from(service, nullifier, anchor, None)
                .await
                .and_then(|range| {
                    let Some((range, attested)) = range else {
                        return Ok(None);
                    };
                    VerifiedRange::verified(
                        range,
                        attested,
                        service.source(),
                        nullifier,
                        anchor,
                        uniqueness_window,
                    )
                    .map(Some)
                });
            if let Some(range) = asked.answer(range) {
                ranges.push(range);
            }
        }
        if ranges.is_empty() {
            asked.none()?;
            return Err(Error::Pruned(
                "no proof service tiles the range from that root to the tip; a vRPC serves it \
                 within its retention, an archive over any gap",
            ));
        }
        // Stable: of two that reach as far, the service asked first.
        ranges.sort_by_key(|range| std::cmp::Reverse(range.blocks));
        Ok(ranges)
    }

    /// The range non-inclusion proof for `nullifier` from the root `anchor`
    /// to the root `end`, verified under `end` attested by the validator:
    /// for a caller that has to end at a root no service's tip is. The
    /// attestation is the one the service relays with its range, as for a
    /// range to a tip, and the validator is asked only if it relays none
    /// that verifies. As there, a service's bad answer costs that service's
    /// range alone, and is the error only if no service has a good one.
    pub(super) async fn range_to(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
        uniqueness_window: u32,
    ) -> Result<VerifiedRange, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let range = async {
                let Some(range) = service
                    .range_non_inclusion_as_of(nullifier, anchor, end)
                    .await?
                else {
                    return Ok(None);
                };
                if range.response.root != *end {
                    return Err(Error::InvalidProof(
                        "a range non-inclusion proof ends at a root other than the one asked for",
                    ));
                }
                let attested = self.attested(end, range.attestation.as_ref()).await?;
                VerifiedRange::verified(
                    range.response,
                    attested,
                    service.source(),
                    nullifier,
                    anchor,
                    uniqueness_window,
                )
                .map(Some)
            }
            .await;
            if let Some(range) = asked.answer(range) {
                return Ok(range);
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service tiles the range between those roots",
        ))
    }

    /// One page of the lifetime range from `anchor`, at most `max_tiles`
    /// tiles ([`RangePage`]): the range to a service's tip, as
    /// [`Self::ranges_to_tips`]' are, where that tip is `held` or extends
    /// it, with the chain from `held` ([`Self::tip`]); or, where the tip is
    /// further than `max_tiles` tiles, the range to the root right after the
    /// block of its last tile, which may be behind `held` as well as past
    /// it, with the chain between the two either way. A service that
    /// ignores the cap and sends the range to its tip has sent a page as
    /// full as the cap or not, and is taken as such. The range, and its
    /// end's place on the history of `held`, are verified before its
    /// service is the one chosen: one that proves nothing asked, or whose
    /// page ends on another history, leaves the next service to be asked.
    pub(super) async fn range_page(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        held: &LedgerRef,
        max_tiles: NonZeroU32,
        uniqueness_window: u32,
    ) -> Result<RangePage, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let page = self
                .range_page_from(
                    service,
                    nullifier,
                    anchor,
                    held,
                    max_tiles,
                    uniqueness_window,
                )
                .await;
            if let Some(page) = asked.answer(page) {
                return Ok(page);
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service tiles the range from that root to a tip that extends the root \
             this wallet holds; a vRPC serves it within its retention, an archive over any gap",
        ))
    }

    /// The range a wallet is told current on: from `anchor` through a root
    /// no older than the newest tip any proof service names that extends
    /// `held`. A service that lags (its tip before a publication another
    /// one has seen, or behind a vRPC whose retention no longer reaches
    /// back) proves nothing short of that tip, and a service whose tip
    /// cannot be read, or that names none, leaves the freshest tip unknown,
    /// which is an error: no proof is taken over a tip that may not be the
    /// newest. A service whose tip the root held extends is behind the
    /// wallet, and holds nothing up: another's proof covers it.
    pub(super) async fn range_to_freshest(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        held: &StateRoot,
        uniqueness_window: u32,
    ) -> Result<(RangeNonInclusionResponse, Extension), Error> {
        let reach = |extension: &Extension| {
            extension
                .onto
                .blocks(held, &extension.tip.root(), "invalid tip consistency proof")
        };
        // Every configured service names its tip: one that names none may
        // be the one that has seen what another has not.
        let mut freshest = 0;
        for service in self.services() {
            let Some((root, relayed)) = service.tip().await? else {
                return Err(Error::Pruned(
                    "a proof service names no current root, so the newest is not known",
                ));
            };
            let tip = self.attested(&root, relayed.as_ref()).await?;
            match self.reach(held, tip, None).await {
                Ok(Reach::Extends(tip)) => freshest = freshest.max(reach(&tip)?),
                Ok(Reach::TooFar) => unreachable!("no bound was given"),
                // No chain from the root held to the tip: the tip is behind
                // it, and so no newer than another service's, if the root
                // held extends it; on neither side, it is on another
                // history, and the error stands.
                Err(Error::Pruned(_)) => {
                    self.consistency(&root, held).await?;
                }
                Err(e) => return Err(e),
            }
        }
        let mut asked = Asked::default();
        for service in self.services() {
            let range = self
                .range_extending_from(service, nullifier, anchor, held, uniqueness_window)
                .await
                .and_then(|range| match range {
                    Some((_, extension)) if reach(&extension)? < freshest => Err(Error::Pruned(
                        "a range non-inclusion proof ends before the newest tip a proof \
                         service names",
                    )),
                    range => Ok(range),
                });
            if let Some(range) = asked.answer(range) {
                return Ok(range);
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service proves the key unspent through the newest tip a proof service \
             names",
        ))
    }

    async fn range_extending_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        held: &StateRoot,
        uniqueness_window: u32,
    ) -> Result<Option<(RangeNonInclusionResponse, Extension)>, Error> {
        let Some((range, attested)) = self.range_from(service, nullifier, anchor, None).await?
        else {
            return Ok(None);
        };
        let verified = VerifiedRange::verified(
            range,
            attested,
            service.source(),
            nullifier,
            anchor,
            uniqueness_window,
        )?;
        match self.reach(held, verified.attested, None).await? {
            Reach::Extends(extension) => Ok(Some((verified.range, extension))),
            Reach::TooFar => unreachable!("no bound was given"),
        }
    }

    async fn range_page_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        held: &LedgerRef,
        max_tiles: NonZeroU32,
        uniqueness_window: u32,
    ) -> Result<Option<RangePage>, Error> {
        let Some((range, attested)) = self
            .range_from(service, nullifier, anchor, Some(max_tiles))
            .await?
        else {
            return Ok(None);
        };
        let verified = VerifiedRange::verified(
            range,
            attested,
            service.source(),
            nullifier,
            anchor,
            uniqueness_window,
        )?;
        // One that is not full ends at the service's tip, which has to be a
        // root the wallet can move onto. A full page may end behind the
        // root held as well as past it, and the next page goes on from it;
        // either way it has to be on the history of the root held, or the
        // wallet cannot catch up onto it.
        let full = verified.range.range.tiles.len() >= max_tiles.get() as usize;
        let onto = if full {
            let end = verified
                .range
                .range
                .tiles
                .last()
                .expect("a verified range has tiles")
                .block
                .ledger();
            if StateRoot::of(&end) != verified.attested.root() {
                return Err(Error::InvalidProof(
                    "a page of a lifetime range does not end at its last tile's block",
                ));
            }
            self.placed(held, &end).await?
        } else {
            match self
                .reach(&StateRoot::of(held), verified.attested, None)
                .await?
            {
                Reach::Extends(extension) => extension.onto,
                Reach::TooFar => unreachable!("no bound was given"),
            }
        };
        Ok(Some(RangePage {
            range: verified.range,
            attested: verified.attested,
            onto,
            last: !full,
            via: service.source(),
        }))
    }

    /// How the ledger `end` stands to the ledger `held`, by a consistency
    /// proof from the older to the newer ([`Self::consistency`]). None
    /// having one is [`Error::Pruned`]: the two are not on one history the
    /// services hold.
    async fn placed(&self, held: &LedgerRef, end: &LedgerRef) -> Result<Onto, Error> {
        let behind = end.n < held.n;
        let (held, end) = (StateRoot::of(held), StateRoot::of(end));
        Ok(if end == held {
            Onto::Held
        } else if behind {
            let (proof, via) = self.consistency(&end, &held).await?;
            Onto::Within { proof, via }
        } else {
            let (proof, via) = self.consistency(&held, &end).await?;
            Onto::Extends { proof, via }
        })
    }

    async fn range_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        max_tiles: Option<NonZeroU32>,
    ) -> Result<Option<(RangeNonInclusionResponse, AttestedRoot)>, Error> {
        let Some(range) = service
            .range_non_inclusion(nullifier, anchor, max_tiles)
            .await?
        else {
            return Ok(None);
        };
        let attested = self
            .attested(&range.response.root, range.attestation.as_ref())
            .await?;
        Ok(Some((range.response, attested)))
    }

    /// The range non-inclusion proof for `nullifier` from the root `anchor`
    /// to the root `end`, which the caller holds attested. `proves` is the
    /// caller's check of the range for what it needs it to show, made here
    /// on each service's answer: one that does not decode or does not pass
    /// costs that service's answer alone, and is the error only if no
    /// service has one that does.
    pub(super) async fn range_as_of(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
        proves: impl Fn(&RangeNonInclusionResponse) -> bool,
    ) -> Result<(RangeNonInclusionResponse, Source), Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let range = service
                .range_non_inclusion_as_of(nullifier, anchor, end)
                .await
                .map_err(Error::from)
                .and_then(|range| match range {
                    Some(range) if !proves(&range.response) => Err(Error::InvalidProof(
                        "a range non-inclusion proof does not verify between the roots asked for",
                    )),
                    range => Ok(range),
                });
            if let Some(range) = asked.answer(range) {
                return Ok((range.response, service.source()));
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service tiles the range between those roots",
        ))
    }

    /// Open the newest history leaf under `end`, a pending sigil's anchor, attested
    /// here: by the signature the service relays with the opening, as any
    /// root a proof stands under is, and by the validator itself only if it
    /// relays none that verifies. The same-root range is one tile, and the
    /// reserved nullifier keeps this lookup independent of the pending
    /// payment's nullifier. A service's bad answer costs that service's
    /// opening alone.
    pub(super) async fn exclusion_ordinal(&self, end: &StateRoot) -> Result<u64, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let ordinal = async {
                let Some(range) = service
                    .range_non_inclusion_as_of(&Nullifier::RESERVED, end, end)
                    .await?
                else {
                    return Ok(None);
                };
                let opening = &range.response.range.anchor_block;
                if range.response.root != *end || !opening.newest(&end.digest()) {
                    return Err(Error::InvalidProof(
                        "a range non-inclusion proof does not open the root asked for",
                    ));
                }
                self.attested(end, range.attestation.as_ref()).await?;
                Ok(Some(opening.ordinal))
            }
            .await;
            if let Some(ordinal) = asked.answer(ordinal) {
                return Ok(ordinal);
            }
        }
        asked.none()?;
        Err(Error::Pruned(
            "no proof service tiles the range between those roots",
        ))
    }

    /// The first publication of `nullifier` from `start` that is evidence:
    /// its inclusion proof verified, its root attested, and that root shown
    /// to extend `start`'s by a consistency proof, over at most `max_gap`
    /// blocks if that is given. A proof at another occurrence cannot
    /// establish terminality, so an occurrence outside those bounds is not
    /// an answer, and the next service is asked.
    ///
    /// A candidate's limit bounds the consistency proof before it is
    /// fetched ([`Self::consistency_within`]): an occurrence past the limit
    /// is not this candidate's whatever the proof says, and one late enough
    /// has no proof a response holds.
    pub(super) async fn publication(
        &self,
        nullifier: &Nullifier,
        start: InclusionStart,
        max_gap: Option<u32>,
    ) -> Result<Sought<LocatedPublication>, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let publication = self
                .publication_from(service, nullifier, start, max_gap)
                .await;
            if let Some(publication) = asked.answer(publication) {
                return Ok(Sought::Found(publication));
            }
        }
        Ok(match asked.none() {
            Ok(()) => Sought::None,
            Err(unknown) => Sought::Unknown(unknown),
        })
    }

    async fn publication_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        start: InclusionStart,
        max_gap: Option<u32>,
    ) -> Result<Option<LocatedPublication>, Error> {
        let Some(response) = service.inclusion_from(nullifier, start).await? else {
            return Ok(None);
        };
        let proof = response.response;
        if !proof.verify(nullifier) {
            return Err(Error::InvalidProof("invalid publication inclusion proof"));
        }
        self.attested(&proof.root, response.attestation.as_ref())
            .await?;
        // The root over itself, from the publication's block, its newest.
        let block = &proof.inclusion.block;
        let chained = if start.root() == proof.root {
            Ok(History::reflexive_extension(
                &block.history_proof,
                &block.leaf(),
            ))
        } else if let Some(max) = max_gap {
            self.consistency_within(&start.root(), &proof.root, max.into())
                .await
                .map(|chain| chain.map(|(proof, _)| proof))
        } else {
            self.consistency(&start.root(), &proof.root)
                .await
                .map(|(proof, _)| Some(proof))
        };
        // An occurrence no service chains to the start, or one past the
        // limit, is not the one sought: this service has none.
        let consistency = match chained {
            Ok(Some(consistency)) => consistency,
            Ok(None) | Err(Error::Pruned(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(gap) =
            History::verified_extension(&proof.root.digest(), &start.root().digest(), &consistency)
        else {
            return Err(Error::InvalidProof("invalid publication consistency proof"));
        };
        if (matches!(start, InclusionStart::After(_)) && gap == 0)
            || max_gap.is_some_and(|max| gap > u64::from(max))
        {
            return Ok(None);
        }
        Ok(Some(LocatedPublication { proof }))
    }

    /// Where the pair `entry` first landed under `nullifier` after the
    /// ledger `after` (`docs/shielded-csv-sigil-mac.md` §5): the published
    /// sigil's record opened in its block's sigil tree, the block the
    /// newest of its ledger, the segment after the entry in its block, and
    /// that ledger attested, from one answer. The services are asked as
    /// this module says: a vRPC that no longer keeps a block after `after`
    /// leaves the archive to be asked. [`Sought::None`] while the pair has
    /// not landed; [`Sought::Unknown`] where no service settled it
    /// ([`inconclusive`]). The landing is checked by `next`
    /// ([`Located::landing`]).
    pub(super) async fn locate(
        &self,
        nullifier: &Nullifier,
        entry: &Entry,
        after: &LedgerRef,
    ) -> Result<Sought<Located>, Error> {
        self.sought(|service| self.located(service, nullifier, entry, after))
            .await
    }

    /// The first evidence `ask` gets from the services in turn, asked as
    /// this module says; an error only where it is not [`inconclusive`].
    async fn sought<'a, T, F: Future<Output = Result<Option<T>, Error>>>(
        &'a self,
        ask: impl Fn(Service<'a>) -> F,
    ) -> Result<Sought<T>, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            if let Some(found) = asked.answer(ask(service).await) {
                return Ok(Sought::Found(found));
            }
        }
        match asked.none() {
            Ok(()) => Ok(Sought::None),
            Err(e) if inconclusive(&e) => Ok(Sought::Unknown(e)),
            Err(e) => Err(e),
        }
    }

    async fn located(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        entry: &Entry,
        after: &LedgerRef,
    ) -> Result<Option<Located>, Error> {
        let answer = match service
            .landing(nullifier, entry, &StateRoot::of(after))
            .await
        {
            Err(ClientError::Status(410)) => {
                return Err(Error::Pruned(
                    "the service does not keep every block since the anchor",
                ));
            }
            answer => answer?,
        };
        let Some(AttestedResponse {
            response,
            attestation,
            ..
        }) = answer
        else {
            return Ok(None);
        };
        if !response.verify(nullifier, entry) {
            return Err(Error::InvalidProof("a landing does not verify"));
        }
        let attested = self.attested(&response.root, attestation.as_ref()).await?;
        Ok(Some(Located {
            inclusion: response.inclusion,
            rest: response.rest,
            attested,
        }))
    }

    /// The watcher's list (`docs/shielded-csv-sigil-mac.md` §7): a
    /// service's list of `nullifier` from the first block after `after`,
    /// through the block holding the first entry `sought` picks, that block
    /// opened as the newest of its ledger with its window leaf, and that
    /// ledger attested. The services are asked as this module says: a vRPC
    /// that no longer retains the block or its window leaves the archive to
    /// be asked. [`Sought::None`] while the list holds no such entry;
    /// [`Sought::Unknown`] where no service settled it ([`inconclusive`]).
    /// The list is checked by whoever reads it ([`ListResponse::verify`]).
    pub(super) async fn listed(
        &self,
        nullifier: &Nullifier,
        sought: impl Fn(&Entry) -> bool,
        after: &LedgerRef,
    ) -> Result<Sought<WatchList>, Error> {
        self.sought(|service| self.listed_from(service, nullifier, &sought, after))
            .await
    }

    async fn listed_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        sought: impl Fn(&Entry) -> bool,
        after: &LedgerRef,
    ) -> Result<Option<WatchList>, Error> {
        let Some(list) = service.list(nullifier, after.n).await? else {
            return Err(Error::Pruned(
                "the service does not retain every block since the excluded anchor",
            ));
        };
        let Some(ordinal) = (list.blocks.iter())
            .find(|block| block.entries.iter().any(&sought))
            .map(|block| block.ordinal)
        else {
            return Ok(None);
        };
        let (tip, _) = sighting(service, nullifier, ordinal, &list.root).await?;
        let published_at = StateRoot::of(&tip.block.ledger());
        let (landed, relayed) = sighting(service, nullifier, ordinal, &published_at).await?;
        if !landed.block.newest(&published_at.digest()) {
            return Err(Error::InvalidProof(
                "the landing block is not the newest of its ledger",
            ));
        }
        let attested = self.attested(&published_at, relayed.as_ref()).await?;
        Ok(Some(WatchList {
            list,
            block: landed.block,
            sighting: landed.smt_proof,
            attested,
        }))
    }

    /// One Exclude step's tiles for `nullifier` from the block after
    /// `anchor` toward the block at `through`: at most
    /// [`EXCLUSION_TILES`], at most `B` apart, the last at `through` if it
    /// is in reach, each opened under the ledger the last is the newest of.
    /// That ledger and the tiles, oldest first
    /// (`docs/shielded-csv-sigil-mac.md` §6.2).
    pub(super) async fn exclusion_tiles(
        &self,
        nullifier: &Nullifier,
        anchor: &LedgerRef,
        through: u64,
        uniqueness_window: u32,
    ) -> Result<(LedgerRef, Vec<HistoricalNonInclusion>), Error> {
        let b = u64::from(uniqueness_window.max(1));
        let mut ordinals = Vec::new();
        let mut at = anchor.n.saturating_sub(1);
        while at < through && ordinals.len() < EXCLUSION_TILES {
            at = (at + b).min(through);
            ordinals.push(at);
        }
        let last = *ordinals.last().ok_or(Error::InvalidProof(
            "an exclusion through a block at or before the anchor",
        ))?;
        let vrpc = Service::Vrpc(&self.vrpc);
        let tip = self.vrpc_tip().await?.response.root;
        let to = sighting(vrpc, nullifier, last, &tip)
            .await?
            .0
            .block
            .ledger();
        let end = StateRoot::of(&to);
        let mut tiles = Vec::with_capacity(ordinals.len());
        for ordinal in ordinals {
            tiles.push(sighting(vrpc, nullifier, ordinal, &end).await?.0);
        }
        Ok((to, tiles))
    }

    /// Whether the sigil with list entry `entry` under `nullifier`,
    /// anchored at `anchor`, can still land: expired only on its expiry
    /// evidence (`docs/shielded-csv-sigil-mac.md` §10 item 12), verified
    /// under a root the validator attests. A service with none, one that is
    /// out, or one whose evidence is under a root not attested yet shows
    /// nothing, and the next is asked.
    pub(super) async fn candidate_expiry(
        &self,
        nullifier: &Nullifier,
        entry: &Entry,
        anchor: StateRoot,
        consensus: Consensus,
    ) -> Result<CandidateExpiry, Error> {
        let mut asked = Asked::default();
        for service in self.services() {
            let evidence = self
                .expiry_from(service, nullifier, entry, &anchor, &consensus)
                .await;
            if let Some(evidence) = asked.answer(evidence) {
                return Ok(CandidateExpiry::Expired(Box::new(evidence)));
            }
        }
        // With no service proving anything, a wrong answer is the error:
        // the caller is not told evidence was merely unavailable.
        match asked.bad {
            Some(bad) => Err(bad),
            None => Ok(CandidateExpiry::Unavailable),
        }
    }

    /// One service's expiry evidence for the sigil, verified under a root
    /// the validator attests, with that attestation; `None` if it has none.
    async fn expiry_from(
        &self,
        service: Service<'_>,
        nullifier: &Nullifier,
        entry: &Entry,
        anchor: &StateRoot,
        consensus: &Consensus,
    ) -> Result<Option<(CandidateExpiryResponse, AttestedRoot)>, Error> {
        let Some(expiry) = service.candidate_expiry(nullifier, anchor).await? else {
            return Ok(None);
        };
        let attested = self
            .attested(&expiry.response.root, expiry.attestation.as_ref())
            .await?;
        expiry
            .response
            .verify_against_root(&attested.root(), nullifier, entry, anchor, consensus)
            .then_some(Some((expiry.response, attested)))
            .ok_or(Error::InvalidProof("invalid pending-coin expiry evidence"))
    }

    /// The DA transaction carrying the sigil with `nullifier`, from a
    /// service's index. A link is a convenience: a service that cannot
    /// answer is passed over, and none answering never fails the flow.
    pub(super) async fn publication_link(
        &self,
        nullifier: &Nullifier,
        anchor: Option<&StateRoot>,
    ) -> Option<String> {
        for service in self.services() {
            let location = service.publication_at(nullifier, anchor).await;
            if let Some(location) = location
                .ok()
                .flatten()
                .filter(|location| is_txid(&location.txid))
            {
                return Some(location.txid);
            }
        }
        None
    }

    /// The DA transaction carrying the block at root `anchor`, when it is
    /// the only one; a convenience as [`Self::publication_link`] is.
    pub(super) async fn block_link(&self, anchor: &StateRoot) -> Option<String> {
        for service in self.services() {
            let block = service.publications_at(anchor).await.ok().flatten();
            if let Some(block) = block
                && let [txid] = block.txids.as_slice()
                && is_txid(txid)
            {
                return Some(txid.clone());
            }
        }
        None
    }
}

/// How many blocks `proof` shows root `to` to be past root `from`. A proof
/// that does not connect the two is a wrong answer.
fn connecting(from: &StateRoot, to: &StateRoot, proof: &HistoryExtension) -> Result<u64, Error> {
    History::verified_extension(&to.digest(), &from.digest(), proof).ok_or(Error::InvalidProof(
        "a consistency proof does not connect the roots asked for",
    ))
}

/// The window leaf of `nullifier` as of the block at `ordinal`, the block
/// opened under `end`, from `service`, verified, with the signature of `end`
/// the service relays beside it, if any.
async fn sighting(
    service: Service<'_>,
    nullifier: &Nullifier,
    ordinal: u64,
    end: &StateRoot,
) -> Result<(HistoricalNonInclusion, Option<SignedRoot>), Error> {
    let AttestedResponse {
        response,
        attestation,
        ..
    } = service
        .window_sighting(nullifier, ordinal, end)
        .await?
        .ok_or(Error::Pruned(
            "the service has no window leaf at that block",
        ))?;
    match response.verify(nullifier) {
        Some((at, _)) if at == ordinal && response.root == *end => {
            Ok((response.proof, attestation))
        }
        _ => Err(Error::InvalidProof("a window sighting does not verify")),
    }
}

/// What the services asked so far have left unsettled: the rules this
/// module states, applied to one answer at a time.
#[derive(Default)]
struct Asked {
    /// The first answer that could not be used yet.
    unusable: Option<Error>,
    /// An outage no later service has answered past.
    out: Option<Error>,
    /// The first answer that was wrong: one that did not decode or verify.
    bad: Option<Error>,
}

impl Asked {
    /// Take one service's answer: `Some` is evidence that passed the
    /// caller's checks, to use at once. Anything else leaves the next
    /// service to be asked: a service with none, one that is out
    /// ([`is_out`]), an answer that cannot be used yet
    /// ([`Error::Unattested`], [`Error::Pruned`]), and a wrong one, which
    /// takes nothing from what another service proves.
    fn answer<T>(&mut self, answer: Result<Option<T>, Error>) -> Option<T> {
        match answer {
            Ok(Some(found)) => return Some(found),
            Ok(None) => self.out = None,
            Err(e) if is_out(&e) => self.out = Some(e),
            Err(e @ (Error::Unattested | Error::Pruned(_))) => {
                self.unusable.get_or_insert(e);
            }
            Err(e) => {
                self.bad.get_or_insert(e);
            }
        }
        None
    }

    /// No service had evidence. That is an answer only if the most complete
    /// service asked said so and none answered wrongly: a wrong answer from
    /// any service comes first, then an unusable one, and an outage stands
    /// unless a later service answered.
    fn none(self) -> Result<(), Error> {
        match self.bad.or(self.unusable).or(self.out) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
