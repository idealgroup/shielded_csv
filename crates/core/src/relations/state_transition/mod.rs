pub mod genesis;
pub mod incoming_coin;
pub mod outgoing_coin;
pub mod ratchet;
pub mod update_ledger_state;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountState,
    claim::{coin::CoinAccumulatorRoot, sigil::AccountStateCommitment},
    ledger::{StateRoot, mmr::MmrConsistencyProof},
    relations::{RelationError, ensure, prepare_sigil::PreparedSigil},
    vrpc::InclusionResponse,
};

/// The proof produced by whichever state-transition relation last advanced an
/// account. Which relation ran is part of the proof, so a later relation
/// checking it can see the shape of what it is trusting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum RelationProof {
    Genesis(genesis::GenesisProof),
    UpdateLedgerState(update_ledger_state::UpdateLedgerStateProof),
    Ratchet(ratchet::RatchetProof),
    IncomingCoin(incoming_coin::IncomingCoinProof),
    OutgoingCoin(outgoing_coin::OutgoingCoinProof),
}

impl RelationProof {
    fn verify(
        &self,
        commitment: AccountStateCommitment,
        ledger_state: StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        match self {
            Self::Genesis(proof) => proof.verify(commitment, ledger_state, uniqueness_window),
            Self::UpdateLedgerState(proof) => {
                proof.verify(commitment, ledger_state, uniqueness_window)
            }
            Self::Ratchet(proof) => proof.verify(commitment, ledger_state, uniqueness_window),
            Self::IncomingCoin(proof) => proof.verify(commitment, ledger_state, uniqueness_window),
            Self::OutgoingCoin(proof) => proof.verify(commitment, ledger_state, uniqueness_window),
        }
    }
}

/// The account transition's proof and public statement. The commitment and
/// ledger state are the recursive verifier's inputs. PCD must bind both to
/// one complete output state, using the state and its opening as private
/// witnesses. The backend proof representation is private.
///
/// The current stub carries separate metadata for the existing host checks.
/// That metadata is outside the recursive proof statement.
///
/// The statement also carries the consensus uniqueness window `B` every
/// predecessor was verified under. A verifier checks it against its own
/// configured window rather than reading `B` off the proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountValidityProof {
    relation: RelationProof,
    /// Commitment to the complete output state of the transition.
    pub commitment: AccountStateCommitment,
    /// The latest ledger root of that same state. Callers authenticate it separately.
    pub ledger_state: StateRoot,
    pub(crate) anchor: StateRoot,
    pub(crate) sent_root: CoinAccumulatorRoot,
    pub(crate) finalised_index: u64,
    /// The consensus uniqueness window the proof chain was verified under.
    pub uniqueness_window: u32,
}

impl AccountValidityProof {
    /// Verify the recursive proof against the statement under the verifier's
    /// configured `uniqueness_window`: a statement for another window, or a
    /// zero window, is rejected. The PCD verifier is currently a stub.
    pub fn verify(&self, uniqueness_window: u32) -> bool {
        self.uniqueness_window == uniqueness_window
            && self
                .relation
                .verify(self.commitment, self.ledger_state, uniqueness_window)
    }
}

/// The private state and opening that a relation uses with its account proof.
#[derive(Clone)]
pub struct Account {
    pub state: AccountState,
    pub proof: AccountValidityProof,
    pub(crate) blind: u128,
}

impl fmt::Debug for Account {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Account")
            .field("state", &self.state)
            .field("proof", &self.proof)
            .finish_non_exhaustive()
    }
}

impl Account {
    /// Assemble the private witness and its proof, for example on wallet reload.
    /// The current host checks are in [`Self::verify`].
    pub fn new(state: AccountState, blind: u128, proof: AccountValidityProof) -> Self {
        Self {
            state,
            proof,
            blind,
        }
    }

    fn from_transition(
        state: AccountState,
        blind: u128,
        relation: RelationProof,
        uniqueness_window: u32,
    ) -> Self {
        let proof = AccountValidityProof {
            relation,
            commitment: state.commit(blind),
            ledger_state: state.ledger_state,
            anchor: state.anchor,
            sent_root: state.sent_root(),
            finalised_index: state.finalised_index,
            uniqueness_window,
        };
        Self::new(state, blind, proof)
    }

    /// Run the current proof stub under the verifier's `uniqueness_window`
    /// and check the state against the proof: its ledger root against the
    /// statement's, and its anchor, sent root and finalised index against the
    /// stub's legacy metadata. The statement's commitment is not opened here,
    /// since the demo mint changes the balance without a transition. When a
    /// relation recursively consumes an account proof, PCD must also require
    /// that its input state opens the verified commitment.
    pub fn verify(&self, uniqueness_window: u32) -> bool {
        self.proof.verify(uniqueness_window)
            && self.proof.ledger_state == self.state.ledger_state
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
) -> Result<(), RelationError> {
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
    )
}
