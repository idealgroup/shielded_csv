//! alice_seed = rng.random()
//! privkey0 = alice_seed.derive_privkey()
//!
//! "genesis state": sigma0 { alice_seed, privkey1 }
//!
//! "genesis sigil"
//! sigil0 = privkey0.sign(sigma0)
//!
//! sigil0 submitted at ledger_height h0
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
//! - Phase 1: sign new account state with old account state priv key, produce sigil for this transition
//! - Phase 2: construct inclusion proof of sigil in ledger
//!

use rand::rngs::StdRng;

use bitcoin::hashes::{Hash, sha256};

use crate::{
    claim::{
        note::{self, Note},
        sigil::{self, AccountStateCommitment, Sigil},
    },
    resource::{
        id::{ID, IDSeed, PrivateKey},
        value::Value,
    },
    state::{
        State,
        ledger::{self, Accumulator, Ledger},
    },
};

/// The account-state commitment for a state whose ephemeral key is `privkey`,
/// blinded by `blind`.
///
/// Placeholder binding: a hash of the state's public key and the blind. It does
/// not yet commit to the *next* ephemeral key (see the account model TODO).
fn commit_account_state(privkey: &PrivateKey, blind: u128) -> AccountStateCommitment {
    let pubkey = privkey.derive_pubkey().to_bytes();
    let mut preimage = [0u8; 48];
    preimage[..32].copy_from_slice(&pubkey);
    preimage[32..].copy_from_slice(&blind.to_le_bytes());
    let digest = sha256::Hash::hash(&preimage);
    AccountStateCommitment(u128::from_le_bytes(digest[..16].try_into().unwrap()))
}

pub struct GenesisAccount {
    seed: IDSeed,
    privkey: PrivateKey,
}

impl GenesisAccount {
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        commit_account_state(&self.privkey, blind)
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
        commit_account_state(&self.privkey, blind)
    }
}

#[derive(Debug, Clone)]
pub enum StateTransitionProof {
    Genesis,
    Finalise,
    UpdateLedgerState,
    IncomingNote,
    OutgoingNote,
}

impl StateTransitionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }

    /// Ingest sigil inclusion and uniqueness proofs
    pub fn finalise(
        &self,
        old_sigil: &Sigil,
        sigil: &Sigil,
        ledger: &Ledger,
    ) -> (StateTransitionProof, Accumulator) {
        assert!(self.verify());

        let sigil_inclusion_proof = ledger.prove_claim_inclusion(sigil);
        assert!(sigil_inclusion_proof.verify());

        let sigil_uniqueness_proof =
            ledger.prove_claim_uniqueness(&sigil.pubkey, &old_sigil.pubkey);
        assert!(sigil_uniqueness_proof.verify());

        (StateTransitionProof::Finalise, ledger.accumulator())
    }
}

impl State for AccountState {
    type Genesis = GenesisAccount;
    type GenesisClaim = (Sigil, sigil::InclusionProof, u128);
    type Claim = Note;
    type ValidityProof = StateTransitionProof;

    /// Initialise an account_state given a genesis_state.
    fn genesis(
        genesis_state: &GenesisAccount,
        genesis_claim: &(Sigil, sigil::InclusionProof, u128),
        account_state: &Self,
    ) -> Self::ValidityProof {
        let (sigil, sigil_inclusion_proof, blind) = genesis_claim;

        // Check genesis state commitment is consistent with sigil
        assert_eq!(genesis_state.commit(*blind), sigil.msg);

        assert_eq!(genesis_state.seed, account_state.id().randomness);

        assert_eq!(
            sigil.pubkey,
            genesis_state.seed.derive_privkey().derive_pubkey()
        );

        assert!(sigil_inclusion_proof.verify());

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
