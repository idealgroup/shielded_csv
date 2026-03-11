use rand::{RngExt, rngs::StdRng};

use crate::{
    claim::Claim,
    ledger::{self, Ledger},
    note::{self, Note, Value},
    resource::Resource,
    state::State,
};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID(u128);

impl ID {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PrivateKey(u128);

impl PrivateKey {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    pub fn derive_pubkey(&self) -> PublicKey {
        // TODO
        PublicKey(0)
    }

    pub fn sign_account_state(&self, account: &Account) -> Tachygram {
        // TODO
        Tachygram {
            pubkey: self.derive_pubkey(),
            sig: Signature,
            msg: (account.ledger_state, account.commit()),
        }
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PublicKey(u128);

#[derive(Debug, PartialEq, Clone)]
pub struct Signature;

#[derive(Debug, PartialEq, Clone)]
pub struct Tachygram {
    pub pubkey: PublicKey,
    pub sig: Signature,
    pub msg: (ledger::Accumulator, AccountCommitment),
}

impl Tachygram {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

#[derive(Debug, PartialEq)]
pub struct NonInclusionProof;

impl Claim for Tachygram {
    type State = Ledger;
    type UniquenessProof = NonInclusionProof;
    type ValidityProof = Signature;
    type SerialNumber = PublicKey;
}

impl Resource for ID {
    type Claim = Tachygram;
    type Owner = Account;
    type State = Account;

    fn create_claim(&self, state: &Self::State, recipient: &Self::Owner) -> Self::Claim {
        state.privkey.sign_account_state(recipient)
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct AccountCommitment(u128);

#[derive(Debug, PartialEq, Clone)]
pub struct Account {
    /// Persistent account ID.
    id: ID,
    /// Ephemeral private key for the current account state.
    privkey: PrivateKey,
    /// Account balance in the current account state.
    pub balance: Value,
    /// All the notes received by this account.
    incoming_notes: Vec<Note>,
    /// All the notes sent by this account.
    pub outgoing_notes: Vec<Note>,
    /// Ledger state
    pub ledger_state: ledger::Accumulator,
}

impl Account {
    pub fn commit(&self) -> AccountCommitment {
        AccountCommitment(self.privkey.0)
    }

    pub fn new_privkey(&self, rng: &mut StdRng) -> Self {
        let mut new_state = self.clone();
        new_state.privkey = PrivateKey::random(rng);

        new_state
    }

    pub fn spend_value(&mut self, value: Value) -> Value {
        self.balance -= value;
        value
    }

    pub fn add_outgoing_note(&mut self, note: Note) {
        self.outgoing_notes.push(note);
    }

    pub fn id(&self) -> ID {
        self.id
    }

    pub fn ledger_state(&self) -> ledger::Accumulator {
        self.ledger_state
    }

    pub fn mint(&mut self, amount: Value) {
        self.balance += amount;
    }

    pub fn random(id: ID, rng: &mut StdRng) -> Self {
        Self {
            id: ID(rng.random()),
            privkey: PrivateKey(rng.random()),
            balance: Value::default(),
            incoming_notes: vec![],
            outgoing_notes: vec![],
            ledger_state: ledger::Accumulator,
        }
    }
}

impl State for Account {
    type Claim = Note;

    fn check_claim(&self, claim: &Self::Claim) {
        // Check that account is receiver of note
        assert_eq!(claim.owner(), self.id);
        todo!()
    }

    fn prove_validity(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::ValidityProof {
        todo!()
    }

    /// The receiver account must not have claimed this note before.
    fn prove_uniqueness(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        assert!(!self.incoming_notes.contains(claim));
        note::NonInclusionProof
    }
}
