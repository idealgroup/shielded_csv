pub mod genesis;
pub mod incoming_coin;
pub mod initialise;
pub mod outgoing_coin;
pub mod ratchet;
pub mod update_ledger_state;

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountState,
    claim::{
        coin::{Coin, CoinAccumulatorRoot},
        sigil::Sigil,
    },
    ledger::{SignedRoot, StateRoot, mmr::MmrAccumulator, mmr::MmrConsistencyProof},
    relations::exclusion::ExclusionEvidence,
    vrpc::InclusionResponse,
};

/// The proof produced by whichever state-transition relation last advanced an
/// account. Which relation ran is part of the proof, so a later relation
/// checking it can see the shape of what it is trusting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationProof {
    Genesis(genesis::GenesisProof),
    Initialise(initialise::InitialiseProof),
    UpdateLedgerState(update_ledger_state::UpdateLedgerStateProof),
    Ratchet(ratchet::RatchetProof),
    IncomingCoin(incoming_coin::IncomingCoinProof),
    OutgoingCoin(outgoing_coin::OutgoingCoinProof),
}

impl RelationProof {
    pub fn verify(&self) -> bool {
        match self {
            Self::Genesis(proof) => proof.verify(),
            Self::Initialise(proof) => proof.verify(),
            Self::UpdateLedgerState(proof) => proof.verify(),
            Self::Ratchet(proof) => proof.verify(),
            Self::IncomingCoin(proof) => proof.verify(),
            Self::OutgoingCoin(proof) => proof.verify(),
        }
    }
}

/// An account's validity proof: the [`RelationProof`] of the transition that
/// last advanced it, together with two fields of the state it attests as the
/// proof's **public inputs** — the account's **anchor**
/// ([`AccountState::anchor`]) and the root of its finalised sent coins
/// ([`AccountState::finalised_root`]).
///
/// Both are public because a verifier holding only the proof has to read
/// them: a coin proof ([`crate::relations::coin::CoinProof`]) carries the
/// sender's account validity proof, and the receiver opens the coin against
/// `finalised_root` and checks `anchor` is a root the validator stands behind
/// *outside* the circuit, by [`Self::anchor_is_attested`] — a signature
/// check no relation can make. The coin's own time — the root of the ratchet
/// that finalised it — is that anchor or an earlier one the proof chains to
/// it, so it follows.
///
/// Inside the circuit each public input is constrained equal to the field of
/// the state being attested; [`Account::verify`] is that constraint, made on
/// the stub. Every relation produces the same proof type, so every one
/// carries both: [`genesis::genesis`] sets them, [`initialise::initialise`]
/// and [`ratchet::ratchet`] move them, and the rest pass them through
/// ([`Self::advanced_by`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountValidityProof {
    pub relation: RelationProof,
    /// The attested state's `anchor`: the root its finalising sigil's
    /// publication proof was verified under, or, for an account that has never
    /// published, the accumulator its ID is bound to.
    pub anchor: StateRoot,
    /// The attested state's finalised-sent-coins root: what a coin proof
    /// opens the coin's leaf against. The all-zero digest until the account
    /// has finalised a coin.
    pub finalised_root: CoinAccumulatorRoot,
}

impl AccountValidityProof {
    /// The recursive verification of the proof itself — the PCD stub.
    pub fn verify(&self) -> bool {
        self.relation.verify()
    }

    /// The proof of a transition that leaves both public inputs where they
    /// are: neither the anchor nor the finalised coins move outside a
    /// publication.
    pub fn advanced_by(self, relation: RelationProof) -> Self {
        Self { relation, ..self }
    }

    /// Whether `anchor` is a root the ledger's validator stands behind:
    /// `tip` must be signed by `validator`, and `consistency` must prove it
    /// an append-only extension of `anchor` — the identity proof when the
    /// two are the same root.
    ///
    /// This is a receiver's own check on an account validity proof, made
    /// outside the relations: it verifies a BIP340 signature, which none of
    /// them do. The relations tie the anchor to the receiving account's own
    /// ledger state instead ([`incoming_coin`]).
    pub fn anchor_is_attested(
        &self,
        validator: &secp256k1::XOnlyPublicKey,
        tip: &SignedRoot,
        consistency: &MmrConsistencyProof,
    ) -> bool {
        let Some(tip) = tip.checked_root(validator) else {
            return false;
        };
        MmrAccumulator::verify_consistency(&tip.digest(), &self.anchor.digest(), consistency)
    }
}

/// An account state together with the proof of its own validity — the unit
/// every relation here consumes and produces. Each relation takes the prior
/// `Account`, recursively verifies its `proof`, and returns the next one
/// wrapping its own freshly-minted proof.
///
/// `state.anchor` and `proof.anchor` are set together: by
/// [`genesis::genesis`] to the root the account's ID binds, and by
/// [`initialise::initialise`] and [`ratchet::ratchet`] to the root the
/// publication verifies under — the one the ledger had right after the
/// sigil's block, which
/// [`crate::vrpc::InclusionResponse::verify_against_root`] proves that
/// root's newest leaf. `proof.finalised_root` likewise tracks
/// `state.finalised_root()`, which only those two relations change. Every
/// other relation passes all of it through untouched.
/// Where a later relation needs the anchor's place in history — the start of
/// an exclusion range — it takes a proof locating the root, never a number.
#[derive(Debug, Clone)]
pub struct Account {
    pub state: AccountState,
    pub proof: AccountValidityProof,
}

impl Account {
    /// Whether this account is fit to be advanced: its proof verifies, and
    /// the public inputs the proof carries — anchor and finalised-coins root
    /// — are the state's own. They are set together by every relation, but
    /// each is a witness on its own, and the proof's are the ones a third
    /// party reads.
    pub fn verify(&self) -> bool {
        self.proof.verify()
            && self.proof.anchor == self.state.anchor
            && self.proof.finalised_root == self.state.finalised_root()
    }
}

/// The check [`initialise::initialise`] and [`ratchet::ratchet`] both make on
/// their claimed output state, once the sigil (ξ) finalising `finalised` (Σ)
/// has published, with `blind` opening ξ's commitment.
///
/// The evidence about ξ comes first, in the order the two pieces compose:
/// [`exclusion::check_exclusion`](crate::relations::exclusion::check_exclusion)
/// proves `finalised.pubkey` — the nullifier ξ exposes — absent since Σ's own
/// anchor up to a root of the account's history the prover chose, chained to
/// `claimed.anchor`, and returns the authenticated end of that range;
/// [`publication::check_publication`](crate::relations::publication::check_publication)
/// then proves ξ itself landed under `claimed.anchor`, close enough after
/// that range for the two to compose. Both live here rather than in the two
/// callers so neither can run one without the other, or against a different
/// history.
///
/// The state constraints follow:
///
/// - `ξ.pubkey == Σ.pubkey` — ξ nullifies exactly this state. The two are
///   independently suppliable witnesses, so the equality needs checking.
/// - `ξ.msg == cm(Σ, blind)` — ξ's commitment opens to Σ's plaintext fields,
///   which is what ties every field of Σ, not just its pubkey, to what was
///   published on-chain. (ξ commits to the state it nullifies; `claimed`'s
///   own commitment is opened by the *next* sigil.)
/// - key schedule shifted down one slot, state anchored where ξ actually
///   landed, its outgoing coins moved into the finalised set.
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
/// `claimed.anchor` is a witness; two hash-only checks pin it. The caller's
/// [`publication::check_publication`](crate::relations::publication) verifies
/// ξ's inclusion proof *under* it with ξ's block as the root's newest leaf,
/// so it has to be the root the ledger had right after ξ landed; and the
/// move onto it goes through
/// [`update_ledger_state::check_ledger_state_advance`], which proves it an
/// append-only extension of `finalised.ledgerState` — the identity proof if
/// it does not move. Every account holds a real root from birth, the genesis
/// root at the least, so there is no first move exempt from that proof.
///
/// `finalising` carries the plaintext of the coins moving from `sentCoins`
/// into `finalisedOutgoingCoins`, whose anchors this sets to the same root
/// the account anchors at.
///
/// `window_blocks` is the consensus uniqueness window `B`, the one public
/// input the evidence checks need: the ledger's rule, held by the verifier,
/// never read off a witness.
///
/// Returns the new state's [`AccountValidityProof`].
#[allow(clippy::too_many_arguments)]
fn check_advance(
    finalised: &AccountState,
    claimed: &AccountState,
    sigil: &Sigil,
    exclusion: &ExclusionEvidence,
    publication: &InclusionResponse,
    finalising: &[Coin],
    blind: u128,
    ledger_consistency: &MmrConsistencyProof,
    window_blocks: u32,
    relation: RelationProof,
) -> AccountValidityProof {
    // Established first, so the evidence below is about this state's own key
    // rather than whatever key the sigil happens to name.
    assert_eq!(
        sigil.pubkey, finalised.pubkey,
        "sigil does not nullify this state"
    );
    assert_eq!(
        sigil.msg,
        finalised.commit(blind),
        "sigil's commitment does not open to the finalised state"
    );

    let covered_through = crate::relations::exclusion::check_exclusion(
        finalised.pubkey,
        finalised.anchor,
        claimed.anchor,
        exclusion,
        window_blocks,
    );
    crate::relations::publication::check_publication(
        sigil,
        covered_through,
        publication,
        &claimed.anchor,
        window_blocks,
    );

    let mut expected = finalised.clone();
    // σ_{i+1}.pubkey = Σ_i.nullifier — the key ξ_i just exposed moves to the
    // front of the schedule.
    expected.pubkey = finalised.nullifier_pubkey;
    // The next nullifier key is picked at random: unconstrained, so the claim
    // passes through.
    expected.nullifier_pubkey = claimed.nullifier_pubkey;
    // Only a genesis state ever carries a committed nonce.
    expected.nullifier_nonce = None;
    // Publishing a sigil is what initialises an account, and this is the only
    // path that publishes one. Already true for a ratchet, which requires it.
    expected.initialised = true;
    // Both ledger fields end at the root the claim anchors at. That root is
    // a witness like any other: what constrains it is the publication proof
    // verifying under it (`check_publication`, run by the caller) and the
    // append-only advance below.
    let published_at = claimed.anchor;
    let ledger_state = update_ledger_state::check_ledger_state_advance(
        finalised.ledger_state,
        published_at,
        ledger_consistency,
    );
    expected.anchor = published_at;
    expected.ledger_state = ledger_state;
    // Move coins from sentCoins to finalisedOutgoingCoins, setting each one's
    // anchor: `finalising` must be exactly those coins, in order.
    let sent = std::mem::take(&mut expected.sent_coins);
    assert_eq!(
        sent, finalising,
        "the coins presented for finalisation are not this state's sent coins"
    );
    expected
        .finalised_sent_coins
        .extend(finalising.iter().map(|coin| coin.anchored(published_at)));

    assert_eq!(
        *claimed, expected,
        "claimed state does not match the transition's constraints"
    );

    AccountValidityProof {
        relation,
        anchor: published_at,
        finalised_root: claimed.finalised_root(),
    }
}
