pub mod genesis;
pub mod incoming_coin;
pub mod outgoing_coin;
pub mod ratchet;
pub mod update_ledger_state;

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountState,
    claim::coin::CoinAccumulatorRoot,
    ledger::{StateRoot, mmr::MmrConsistencyProof},
    relations::{RelationError, ensure, prepare_sigil::PreparedSigil},
    vrpc::InclusionResponse,
};

/// The proof produced by whichever state-transition relation last advanced an
/// account. Which relation ran is part of the proof, so a later relation
/// checking it can see the shape of what it is trusting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationProof {
    Genesis(genesis::GenesisProof),
    UpdateLedgerState(update_ledger_state::UpdateLedgerStateProof),
    Ratchet(ratchet::RatchetProof),
    IncomingCoin(incoming_coin::IncomingCoinProof),
    OutgoingCoin(outgoing_coin::OutgoingCoinProof),
}

impl RelationProof {
    pub fn verify(&self) -> bool {
        match self {
            Self::Genesis(proof) => proof.verify(),
            Self::UpdateLedgerState(proof) => proof.verify(),
            Self::Ratchet(proof) => proof.verify(),
            Self::IncomingCoin(proof) => proof.verify(),
            Self::OutgoingCoin(proof) => proof.verify(),
        }
    }
}

/// An account's validity proof: the [`RelationProof`] of the transition that
/// last advanced it, together with three fields of the state it attests as
/// the proof's **public inputs** — the account's **anchor**
/// ([`AccountState::anchor`]), the root of its sent coins
/// ([`AccountState::sent_root`]) and its finalised index
/// ([`AccountState::finalised_index`]).
///
/// They are public to the next proof only: a transition, which reads them as
/// its predecessor's, or [`prepare_sigil`](crate::relations::prepare_sigil),
/// which exposes the sent root and count in its own statement. A payee never
/// holds an account validity proof: it gets a prepared sigil and, once the
/// sigil lands, a coin proof ([`crate::relations::coin::CoinProof`]), whose
/// statement carries the publication root as the coin's time.
///
/// Inside the circuit each public input is constrained equal to the field of
/// the state being attested; [`Account::verify`] is that constraint, made on
/// the stub. Every relation produces the same proof type, so every one
/// carries all three: [`genesis::genesis`] sets them, [`ratchet::ratchet`]
/// moves the anchor and the index, [`outgoing_coin`] moves the root, and the rest pass them
/// through ([`Self::advanced_by`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountValidityProof {
    pub relation: RelationProof,
    /// The attested state's `anchor`: the root its finalising sigil's
    /// publication proof was verified under, or, for an account that has never
    /// published, the accumulator its ID is bound to. The time of every coin
    /// a proof at this anchor hands over.
    pub anchor: StateRoot,
    /// The attested state's sent-coins root: what a coin proof opens the
    /// coin's leaf against. The all-zero digest until the account has sent a
    /// coin.
    pub sent_root: CoinAccumulatorRoot,
    /// How many leading sent coins the attested state has finalised: a coin
    /// proof's coin must sit below this index.
    pub finalised_index: u64,
}

impl AccountValidityProof {
    /// The recursive verification of the proof itself — the PCD stub.
    pub fn verify(&self) -> bool {
        self.relation.verify()
    }

    /// The proof of a transition that leaves every public input where it is.
    pub fn advanced_by(self, relation: RelationProof) -> Self {
        Self { relation, ..self }
    }

    /// The proof of a transition that appended a sent coin, moving the sent
    /// root and nothing else.
    pub fn with_sent_root(self, relation: RelationProof, sent_root: CoinAccumulatorRoot) -> Self {
        Self {
            relation,
            sent_root,
            ..self
        }
    }
}

/// An account state together with the proof of its own validity — the unit
/// every relation here consumes and produces. Each relation takes the prior
/// `Account`, recursively verifies its `proof`, and returns the next one
/// wrapping its own freshly-minted proof.
///
/// `state.anchor` and `proof.anchor` are set together: by
/// [`genesis::genesis`] to the root the account's ID binds, and by
/// [`ratchet::ratchet`] to the root the publication verifies under — the one the ledger had right after the
/// sigil's block, which
/// [`crate::vrpc::InclusionResponse::verify_against_root`] proves that
/// root's newest leaf. `proof.finalised_index` likewise tracks
/// `state.finalised_index`, which only a ratchet changes, and
/// `proof.sent_root` tracks `state.sent_root()`, which only
/// [`outgoing_coin`] changes. Every other relation passes all of it through
/// untouched.
/// Where a later relation needs the anchor's place in history — the start of
/// an exclusion range — it takes a proof locating the root, never a number.
#[derive(Debug, Clone)]
pub struct Account {
    pub state: AccountState,
    pub proof: AccountValidityProof,
}

impl Account {
    /// Whether this account is fit to be advanced: its proof verifies, and
    /// the public inputs the proof carries — anchor, sent root and finalised
    /// index — are the state's own. They are set together by every relation,
    /// but each is a witness on its own, and the proof's are the ones a
    /// third party reads.
    pub fn verify(&self) -> bool {
        self.proof.verify()
            && self.proof.anchor == self.state.anchor
            && self.proof.sent_root == self.state.sent_root()
            && self.proof.finalised_index == self.state.finalised_index
    }
}

/// The check [`ratchet::ratchet`] makes on its claimed output state, once the
/// sigil (ξ) finalising `finalised` (Σ) has published, with `blind` opening
/// ξ's commitment.
///
/// The predecessor proof is the prepared sigil
/// ([`prepare_sigil`](crate::relations::prepare_sigil::prepare_sigil)), not
/// Σ's own validity proof: it verified that proof, and its statement carries
/// ξ. Σ has to open ξ's commitment — `ξ.pubkey == Σ.pubkey` and
/// `ξ.msg == cm(Σ, blind)` — which is what makes Σ the state the prepared
/// sigil is about; the two are independently suppliable witnesses, so the
/// equalities need checking.
///
/// Then the publication: [`verify_sigil`](crate::relations::prepare_sigil::verify_sigil)
/// proves ξ itself landed under `claimed.anchor`, that root an extension of
/// the one the exclusion evidence ended at, close enough after it for the two
/// to compose. The exclusion evidence itself was checked when the sigil was
/// prepared.
///
/// The state constraints follow: key schedule shifted down one slot, state
/// anchored where ξ actually landed, every sent coin finalised.
///
/// `claimed.nullifier_pubkey` is picked at random and so has no formula to
/// check against: it is copied from `claimed` into the expected state before
/// the comparison. Every other field is constrained.
///
/// Both ledger fields end at **the root the claim anchors at**, not at
/// `sigil.anchor`: the latter names the most recent root *before* ξ's
/// publication, so anchoring there would let a later lifetime exclusion range
/// reach back past where ξ landed. Publishing is also the moment the account
/// demonstrably learns of a later root, so `ledgerState` moves with it rather
/// than lagging at what the account knew when it signed.
///
/// `claimed.anchor` is a witness; two hash-only checks pin it. `verify_sigil`
/// verifies ξ's inclusion proof *under* it with ξ's block as the root's
/// newest leaf, so it has to be the root the ledger had right after ξ
/// landed; and the move onto it goes through
/// [`update_ledger_state::check_ledger_state_advance`], which proves it an
/// append-only extension of `finalised.ledgerState` — the identity proof if
/// it does not move. Every account holds a real root from birth, the genesis
/// root at the least, so there is no first move exempt from that proof.
/// `sigil_chain` is the same kind of proof from the exclusion evidence's
/// root; a wallet signs against the ledger state it holds, so the two are
/// one proof.
///
/// Finalising the sent coins is one assignment: `finalisedIndex` becomes
/// the sent count, read off the accumulator's peaks. The accumulator does
/// not move — a coin's leaf is fixed when it is sent — and the coins take the
/// publication root as their time from the proof that hands them over.
///
/// `uniqueness_window` is the consensus uniqueness window `B`, the one public
/// input the evidence checks need: the ledger's rule, held by the verifier,
/// never read off a witness.
///
/// Returns the new state's [`AccountValidityProof`], or the first violated
/// constraint.
#[allow(clippy::too_many_arguments)]
fn check_advance(
    finalised: &AccountState,
    claimed: &AccountState,
    prepared: &PreparedSigil,
    publication: &InclusionResponse,
    blind: u128,
    sigil_chain: &MmrConsistencyProof,
    ledger_consistency: &MmrConsistencyProof,
    uniqueness_window: u32,
    relation: RelationProof,
) -> Result<AccountValidityProof, RelationError> {
    ensure(prepared.verify(), "prepared sigil proof does not verify")?;
    // Σ is the state the prepared sigil is about: it opens the commitment
    // the sigil carries.
    let sigil = &prepared.sigil;
    ensure(
        sigil.pubkey == finalised.pubkey,
        "sigil does not nullify this state",
    )?;
    ensure(
        sigil.msg == finalised.commit(blind),
        "sigil's commitment does not open to the finalised state",
    )?;

    crate::relations::prepare_sigil::verify_sigil(
        prepared,
        publication,
        &claimed.anchor,
        sigil_chain,
        uniqueness_window,
    )?;

    let mut expected = finalised.clone();
    // σ_{i+1}.pubkey = Σ_i.nullifier — the key ξ_i just exposed moves to the
    // front of the schedule.
    expected.pubkey = finalised.nullifier_pubkey;
    // The next nullifier key is picked at random: unconstrained, so the claim
    // passes through.
    expected.nullifier_pubkey = claimed.nullifier_pubkey;
    // Both ledger fields end at the root the claim anchors at. That root is
    // a witness like any other: what constrains it is the publication proof
    // verifying under it (`verify_sigil`, above) and the append-only advance
    // below.
    let published_at = claimed.anchor;
    let ledger_state = update_ledger_state::check_ledger_state_advance(
        finalised.ledger_state,
        published_at,
        ledger_consistency,
    )?;
    expected.anchor = published_at;
    expected.ledger_state = ledger_state;
    // Every coin sent so far is finalised by this publication: the sigil
    // committed to the whole sent accumulator, so the watermark moves to its
    // count.
    expected.finalised_index = expected.sent_count();

    ensure(
        *claimed == expected,
        "claimed state does not match the transition's constraints",
    )?;

    Ok(AccountValidityProof {
        relation,
        anchor: published_at,
        sent_root: claimed.sent_root(),
        finalised_index: claimed.finalised_index,
    })
}
