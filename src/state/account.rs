//! alice_seed = rng.random()
//! privkey0 = alice_seed.derive_privkey()
//!
//! "genesis state": sigma0 { alice_seed, privkey1 }
//!
//! "genesis tachygram"
//! tachygram0 = privkey0.sign(sigma0)
//!
//! tachygram0 submitted at ledger_height h0
//!
//! AliceID { seed, ledger_height = h0 }
//!
//! `AccountState` vs `FinalisedAccountState`?
//! - can keep advancing account state without finalising, i.e. when receiving payments
//!     - don't change private key
//! - but the moment we want to send a note we should finalise the account state
//!     - use private key from prev `FinalisedAccountState` to nullify on-chain
//!
//! Two-phase account state transition:
//! - Phase 1: sign new account state with old account state priv key, produce tachygram for this transition
//! - Phase 2: construct inclusion proof of tachygram in ledger
//!

use rand::rngs::StdRng;

use crate::{
    claim::{
        note::{self, Note},
        tachygram::{self, AccountStateCommitment, Tachygram},
    },
    resource::{
        id::{ID, IDSeed, PrivateKey},
        value::Value,
    },
    state::{
        State,
        hardware::HardwareProof,
        ledger::{self, Accumulator, Ledger},
    },
};

pub struct GenesisAccount {
    seed: IDSeed,
    privkey: PrivateKey,
}

impl GenesisAccount {
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        AccountStateCommitment(self.privkey.0 ^ blind)
    }

    pub fn from_seed(seed: IDSeed, rng: &mut StdRng) -> Self {
        Self {
            seed,
            privkey: PrivateKey::random(rng),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountState {
    /// Persistent account ID.
    pub id: ID,
    /// Ephemeral private key for the current account state.
    pub privkey: PrivateKey,
    /// Account balance in the current account state.
    pub balance: Value,
    /// All the notes received by this account.
    pub incoming_notes: Vec<note::SerialNumber>,
    /// All the notes sent by this account.
    pub outgoing_notes: Vec<note::SerialNumber>,
    /// Ledger state
    pub ledger_state: ledger::Accumulator,
}

impl AccountState {
    pub fn id(&self) -> ID {
        self.id
    }

    pub fn new_privkey(&self, privkey: PrivateKey) -> Self {
        let mut new_state = self.clone();
        new_state.privkey = privkey;

        new_state
    }

    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        AccountStateCommitment(self.privkey.0 ^ blind)
    }
}

#[derive(Debug, Clone)]
pub enum StateTransitionProof {
    Genesis,
    Finalise,
    UpdateLedgerState,
    IncomingNote,
    OutgoingNote,
    Hardware(HardwareProof),
}

impl StateTransitionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }

    /// Ingest tachygram inclusion and uniqueness proofs
    /// TODO: abstract this over consensus and hardware
    pub fn finalise(
        &self,
        old_tachygram: &Tachygram,
        tachygram: &Tachygram,
        ledger: &Ledger,
    ) -> (StateTransitionProof, Accumulator) {
        assert!(self.verify());

        // FIXME include tachygram well formation proof?

        let tachygram_inclusion_proof = ledger.prove_claim_inclusion(tachygram);
        assert!(tachygram_inclusion_proof.verify());

        let tachygram_uniqueness_proof =
            ledger.prove_claim_uniqueness(&tachygram.pubkey, &old_tachygram.pubkey);
        assert!(tachygram_uniqueness_proof.verify());

        (StateTransitionProof::Finalise, ledger.accumulator())
    }
}

impl State for AccountState {
    type Genesis = GenesisAccount;
    type GenesisClaim = (Tachygram, tachygram::InclusionProof);
    type Claim = Note;
    type ValidityProof = StateTransitionProof;

    /// Initialise an account_state given a genesis_state.
    fn genesis(
        genesis_state: &GenesisAccount,
        genesis_claim: &(Tachygram, tachygram::InclusionProof),
        account_state: &Self,
    ) -> Self::ValidityProof {
        let (tachygram, tachygram_inclusion_proof) = genesis_claim;
        assert_eq!(genesis_state.seed, account_state.id().randomness);

        assert_eq!(
            tachygram.pubkey,
            genesis_state.seed.derive_privkey().derive_pubkey()
        );

        assert!(tachygram_inclusion_proof.verify());
        // FIXME Must we check genesis state commitment is consistent with
        // tachygram?

        StateTransitionProof::Genesis
    }

    /// Add note to account state, and produce validity proof for new state.
    /// This can be an incoming or outgoing note.
    fn update(
        &mut self,
        note: &Note,
        note_validity_proof: &note::ValidityProof,
        state_transition_proof: &StateTransitionProof,
    ) -> Self::ValidityProof {
        assert!(state_transition_proof.verify());
        let old_state = self.clone();

        if note.owner() == self.id() {
            // Incoming note
            assert!(note_validity_proof.verify());
            self.incoming_notes.push(note.serial_number);
            self.balance += note.value;

            // TODO:
            // Advance account.ledger_state to max(account.ledger_state, note.ledger_state)
            // and assert that they are in the same fork

            StateTransitionProof::IncomingNote
        } else {
            // Outgoing note
            self.outgoing_notes.push(note.serial_number);
            self.balance -= note.value;

            StateTransitionProof::OutgoingNote
        }
    }

    fn prove_claim_inclusion(&self, note: &Note) -> note::InclusionProof {
        assert!(self.balance >= note.value);

        note::InclusionProof(0)
    }

    /// The receiver account must not have claimed this note before.
    fn prove_claim_uniqueness(
        &self,
        note_sn: &note::SerialNumber,
        _aux: &(),
    ) -> note::NonInclusionProof {
        // Incoming note
        assert!(!self.incoming_notes.contains(&note_sn));
        note::NonInclusionProof::Proof(0)
    }
}
