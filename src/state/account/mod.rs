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

pub mod schnorr_sig;
pub mod account_state;
pub use account_state::{AccountState, BalanceError};

use bitcoin::XOnlyPublicKey;
use rand::rngs::StdRng;

use crate::{
    account::schnorr_sig::random_nonce, claim::{
        coin::{self, Coin, CoinId},
        sigil::{self, AccountStateCommitment, Sigil},
    }, hash::hash_bytes, ledger::StateRoot, resource::{
        id::{Address, ID, IDSeed, PrivateKey, PublicKey}, value::Value,
    }, state::{State, ledger::Validator},
};

/// The commitment to a *genesis* account state: before the first transition
/// the state is nothing but its ephemeral key, so the commitment binds that
/// key, hidden by `blind`.
fn commit_genesis_state(privkey: &PrivateKey, blind: u128) -> AccountStateCommitment {
    let mut preimage = [0u8; 48];
    preimage[..32].copy_from_slice(&privkey.derive_pubkey().to_bytes());
    preimage[32..].copy_from_slice(&blind.to_le_bytes());
    AccountStateCommitment(hash_bytes(&preimage))
}

pub struct GenesisAccount {
    seed: IDSeed,
    privkey: PrivateKey,
}

impl GenesisAccount {
    /// Initialise an account_state given a genesis_state.
    fn initialise(
        &self,
        genesis_claim: &(Sigil, sigil::InclusionProof, u128),
        account_state: &AccountState,
    ) -> StateTransitionProof {
        let (sigil, sigil_inclusion_proof, blind) = genesis_claim;

        // Check genesis state commitment is consistent with sigil
        assert_eq!(self.commit(*blind), sigil.msg);

        // The account state must commit to the genesis key and to the identity
        // — both per spec functions of `id = (seed, com(ledger))`, so both are
        // bound to the very ledger accumulator the state is anchored to, not to
        // the seed alone.
        let accumulator = account_state.ledger_state.digest();
        let genesis_key = self
            .seed
            .genesis_privkey(&accumulator)
            .derive_pubkey();
        assert_eq!(account_state.pubkey, genesis_key);
        assert_eq!(sigil.pubkey, genesis_key);
        assert_eq!(
            account_state.identity,
            self.seed.identity(&accumulator)
        );

        assert!(sigil_inclusion_proof.verify());

        StateTransitionProof::Genesis
    }

    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        commit_genesis_state(&self.privkey, blind)
    }

    pub fn from_seed(seed: IDSeed, rng: &mut StdRng) -> Self {
        Self {
            seed,
            privkey: PrivateKey::random(rng),
        }
    }
}

/// A client's account: the wallet-side wrapper that owns the private key, the
/// account ID, and the committed [`AccountState`]. The key and ID are not part
/// of the proven state, so they live here rather than on [`AccountState`].
#[derive(Debug, Clone)]
pub struct Account {
    id: ID,
    // Held for the exploratory State-trait account model (signing transitions
    // via [`crate::state::ledger::Validator`]); the shipping wallet
    // ([`crate::wallet::Wallet`]) derives its keys from a BIP32 seed instead.
    #[allow(dead_code)]
    privkey: PrivateKey,
    /// Blinding factor opening the account's address.
    blind: u128,
    state: AccountState,
}

impl Account {
    /// A fresh, zero-balance account for `id`/`privkey`, with its state
    /// commitment hidden by `blind`.
    pub fn new(
        id: ID,
        blind: u128,
        ledger_state: StateRoot,
        rng: &mut StdRng,
    ) -> Self {
        let privkey = id.genesis_privkey();
        let pubkey = privkey.derive_pubkey();

        let nullifier_privkey = PrivateKey::random(rng);
        let nullifier_pubkey = nullifier_privkey.derive_pubkey();
        let nullifier_nonce = random_nonce(rng);

        let empty_bytestring = [0u8; 32];

        let state = AccountState {
            identity: id.identity(),
            balance: Value::default(),
            prev_pubkey: PublicKey(XOnlyPublicKey::from_slice(&empty_bytestring).expect("Failed to create pubkey")),
            pubkey,
            nullifier_privkey,
            nullifier_pubkey,
            nullifier_nonce,
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            finalised_sent_coins: Vec::new(),
            ledger_state,
            finalised_ledger_state: StateRoot(empty_bytestring),
        };
        Self {
            id,
            privkey,
            blind,
            state,
        }
    }

    /// This account's diversified address at blind index `index`.
    ///
    /// Follows the same construction as the shipping wallet: a blinded
    /// commitment to the account **ID** (see [`Address`]), not to any key —
    /// which is what the spec asks for, and what lets an address outlive the
    /// ephemeral keys that rotate under it.
    pub fn address(&self, index: u32) -> Address {
        self.id.address(index)
    }

    pub fn id(&self) -> ID {
        self.id
    }

    /// The account's identity digest — what its addresses open to.
    pub fn identity(&self) -> crate::hash::Digest {
        self.state.identity
    }

    pub fn balance(&self) -> Value {
        self.state.balance
    }

    /// The committed state — the part that is persisted and proven.
    pub fn state(&self) -> &AccountState {
        &self.state
    }

    /// Commitment to the current account state, blinded by the account's blind.
    pub fn commit(&self) -> AccountStateCommitment {
        self.state.commit(self.blind)
    }

    /// Credit `amount` to the balance (bootstrap mint).
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.state.mint(amount)
    }

    /// Spend `amount` to `recipient`, returning the coin.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        self.state.send(recipient, amount)
    }

    /// Receive a coin addressed to one of this account's issued addresses,
    /// scanning blind indices `0..issued` for the opening.
    pub fn receive(&mut self, coin: &Coin, issued: u32) -> Result<(), BalanceError> {
        let blind = (0..issued)
            .map(|index| self.id.randomness.address_blind(index))
            .find(|blind| Address::derive(&self.state.identity, blind) == coin.recipient)
            .ok_or(BalanceError::WrongRecipient)?;
        self.state.receive(coin, &blind)
    }
}

#[derive(Debug, Clone)]
pub enum StateTransitionProof {
    Genesis,
    Finalise,
    UpdateLedgerState,
    IncomingCoin,
    OutgoingCoin,
}

impl StateTransitionProof {
    pub fn verify(&self) -> bool {
        // TODO: verify the real recursive account-chain proof.
        true
    }

    /// Ingest sigil inclusion and uniqueness proofs
    pub fn finalise(
        &self,
        old_sigil: &Sigil,
        sigil: &Sigil,
        validator: &Validator,
    ) -> (StateTransitionProof, StateRoot) {
        assert!(self.verify());

        let sigil_inclusion_proof = validator.prove_claim_inclusion(sigil);
        assert!(sigil_inclusion_proof.verify());

        let sigil_uniqueness_proof =
            validator.prove_claim_uniqueness(&sigil.pubkey, &old_sigil.pubkey);
        assert!(
            sigil_uniqueness_proof
                .verify_tip(&validator.ledger().root().digest(), &sigil.nullifier())
        );

        (StateTransitionProof::Finalise, validator.ledger().root())
    }
}

impl State for AccountState {
    type Claim = Coin;
    type ValidityProof = StateTransitionProof;

    /// Add a coin to the account state, producing a validity proof for the new
    /// state. A coin addressed to this account is credited (incoming); anything
    /// else is debited (outgoing).
    fn update(
        &mut self,
        claim: &Coin,
        coin_validity_proof: &coin::ValidityProof,
        state_transition_proof: &StateTransitionProof,
    ) -> Self::ValidityProof {
        assert!(state_transition_proof.verify());

        // Which transition this is comes from the proof the caller brings, not
        // from guessing at the payee: an incoming coin arrives with the blind
        // opening its address as ours (the transition-4 witness). `receive`
        // still pins the identity, so a wrong blind is rejected there.
        if let coin::ValidityProof::Receive(.., blind) = coin_validity_proof {
            // Incoming coin
            assert!(coin_validity_proof.verify());
            self.receive(claim, blind).expect("valid incoming coin");

            // TODO: advance account.ledger_state to
            // max(account.ledger_state, coin.ledger_state) and assert that
            // both are on the same fork.

            StateTransitionProof::IncomingCoin
        } else {
            // Outgoing coin
            self.sent_coins.push(claim.identifier);
            self.balance = self
                .balance
                .checked_sub(claim.amount)
                .expect("sufficient balance for outgoing coin");
            StateTransitionProof::OutgoingCoin
        }
    }

    fn prove_claim_inclusion(&self, claim: &Coin) -> coin::InclusionProof {
        assert!(self.balance >= claim.amount);

        coin::InclusionProof(0)
    }

    /// The receiver account must not have claimed this coin before.
    fn prove_claim_uniqueness(&self, identifier: &CoinId, _aux: &()) -> coin::NonInclusionProof {
        // Incoming coin
        assert!(!self.received_coins.contains(identifier));
        coin::NonInclusionProof::Proof(0)
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use super::*;

    fn account(secret: u128, blind: u128) -> Account {
        let mut rng = StdRng::seed_from_u64(42);

        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(&secret.to_le_bytes());
        let seed = IDSeed(seed);
        let ledger_state = StateRoot::empty();
        let id = ID {
            randomness: seed,
            ledger_accumulator: ledger_state.digest(),
        };
        Account::new(
            id,
            blind,
            ledger_state,
            &mut rng
        )
    }

    #[test]
    fn mint_send_receive_moves_balance() {
        let mut alice = account(1, 100);
        let mut bob = account(2, 200);

        alice.mint(Value(10)).unwrap();
        assert_eq!(alice.balance(), Value(10));

        let coin = alice.send(bob.address(0), Value(3)).unwrap();
        assert_eq!(alice.balance(), Value(7));
        assert_eq!(coin.amount, Value(3));
        assert_eq!(coin.recipient(), bob.address(0));

        bob.receive(&coin, 1).unwrap();
        assert_eq!(bob.balance(), Value(3));
    }

    #[test]
    fn send_rejects_overspend() {
        let mut alice = account(1, 100);
        let bob = account(2, 200);
        alice.mint(Value(5)).unwrap();
        assert_eq!(
            alice.send(bob.address(0), Value(6)),
            Err(BalanceError::InsufficientBalance)
        );
        // Balance is unchanged after a failed send.
        assert_eq!(alice.balance(), Value(5));
    }

    #[test]
    fn receive_rejects_wrong_recipient_and_replay() {
        let mut alice = account(1, 100);
        let mut bob = account(2, 200);
        let mut mallory = account(3, 300);
        alice.mint(Value(10)).unwrap();
        let coin = alice.send(bob.address(0), Value(4)).unwrap();

        // A coin for Bob cannot be received by Mallory.
        assert_eq!(mallory.receive(&coin, 1), Err(BalanceError::WrongRecipient));
        // Bob receives it once...
        bob.receive(&coin, 1).unwrap();
        // ...but not twice.
        assert_eq!(bob.receive(&coin, 1), Err(BalanceError::AlreadyReceived));
        assert_eq!(bob.balance(), Value(4));
    }

    #[test]
    fn commitment_binds_the_full_state_and_the_blind() {
        let alice = account(1, 100);
        let base = alice.state().commit(100);

        // The blind hides: same state, different blind, different commitment.
        assert_ne!(base, alice.state().commit(101));

        let mut s = alice.state().clone();
        s.balance = Value(1);
        assert_ne!(base, s.commit(100));

        let mut s = alice.state().clone();
        s.ledger_state = StateRoot([9u8; 32]);
        assert_ne!(base, s.commit(100));

        // The received/sent boundary is unambiguous: the same coin id lands in
        // different commitments depending on which list holds it.
        let mut received = alice.state().clone();
        received.received_coins.push([9u8; 32]);
        let mut sent = alice.state().clone();
        sent.sent_coins.push([9u8; 32]);
        assert_ne!(base, received.commit(100));
        assert_ne!(base, sent.commit(100));
        assert_ne!(received.commit(100), sent.commit(100));
    }

    #[test]
    fn distinct_sends_have_distinct_coin_ids() {
        let mut alice = account(1, 100);
        let bob = account(2, 200);
        alice.mint(Value(10)).unwrap();
        let a = alice.send(bob.address(0), Value(1)).unwrap();
        let b = alice.send(bob.address(0), Value(1)).unwrap();
        assert_ne!(a.identifier, b.identifier);
    }
}
