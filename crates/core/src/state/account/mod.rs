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

pub mod account_state;
pub use account_state::{AccountState, BalanceError};

use crate::{
    claim::{coin::Coin, sigil::AccountStateCommitment},
    ledger::StateRoot,
    resource::{
        id::{Address, ID, PrivateKey},
        value::Value,
    },
};

/// A client's account: the wallet-side wrapper that owns the private key, the
/// account ID, and the committed [`AccountState`]. The key and ID are not part
/// of the proven state, so they live here rather than on [`AccountState`].
#[derive(Debug, Clone)]
pub struct Account {
    id: ID,
    // Held for the exploratory State-trait account model (signing transitions
    // via [`crate::state::ledger::Validator`]); the shipping wallet
    // (`glass_wallet::Wallet`) derives its keys from a BIP32 seed instead.
    #[allow(dead_code)]
    privkey: PrivateKey,
    /// Blinding factor opening the account's address.
    blind: u128,
    state: AccountState,
    /// The coins received, kept beside the state as the witness its
    /// received root is updated from.
    received: Vec<Coin>,
}

impl Account {
    /// A fresh, zero-balance account for `id`/`privkey`, with its state
    /// commitment hidden by `blind`.
    pub fn new(id: ID, blind: u128, ledger_state: StateRoot) -> Self {
        let privkey = id.genesis_privkey();
        let state = AccountState::genesis(
            id.identity(),
            privkey.derive_pubkey(),
            id.ephemeral_privkey(1).derive_pubkey(),
            ledger_state,
        );
        Self {
            id,
            privkey,
            blind,
            state,
            received: Vec::new(),
        }
    }

    /// This account's diversified address at blind index `index`.
    ///
    /// Follows the same construction as the shipping wallet: a commitment to
    /// a per-address key and, blinded, to the account **ID** (see
    /// [`Address`]) — never to the ephemeral keys that rotate under it.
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
        let index = (0..issued)
            .find(|&index| self.id.address(index) == coin.recipient)
            .ok_or(BalanceError::WrongRecipient)?;
        let key = self.id.randomness.address_key(index).derive_pubkey();
        let blind = self.id.randomness.address_blind(index);
        let absence = account_state::received_coin_absence(&self.received, &coin.identifier)
            .ok_or(BalanceError::AlreadyReceived)?;
        self.state.receive(coin, &key, &blind, &absence)?;
        self.received.push(*coin);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;

    fn account(secret: u128, blind: u128) -> Account {
        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(&secret.to_le_bytes());
        let seed = IDSeed(seed);
        let ledger_state = StateRoot::empty();
        let id = ID {
            randomness: seed,
            ledger_accumulator: ledger_state.digest(),
        };
        Account::new(id, blind, ledger_state)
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

        // The received/sent boundary is unambiguous: the same coin lands in
        // different commitments depending on which list holds it.
        let coin = Coin {
            identifier: [9u8; 32],
            recipient: Address(crate::hash::ZERO_DIGEST),
            amount: Value(1),
            anchor: StateRoot::empty(),
        };
        let mut received = alice.state().clone();
        received.received = crate::claim::coin::CoinAccumulatorRoot(
            crate::ledger::accumulator::Accumulator::get_root(&account_state::received_coins_smt(
                &[coin],
            )),
        );
        let mut sent = alice.state().clone();
        sent.sent = sent.sent.append(&coin.outgoing_leaf());
        assert_ne!(base, received.commit(100));
        assert_ne!(base, sent.commit(100));
        assert_ne!(received.commit(100), sent.commit(100));
    }

    #[test]
    fn the_append_index_distinguishes_sends_with_identical_debit_state_and_terms() {
        let mut alice = account(1, 100);
        let bob = account(2, 200);
        alice.mint(Value(10)).unwrap();
        let first = alice.send(bob.address(0), Value(1)).unwrap();
        let first_debit = alice.state().hash();

        // Restore the balance so the append index alone changes the identifier.
        alice.mint(Value(1)).unwrap();
        let second = alice.send(bob.address(0), Value(1)).unwrap();
        assert_eq!(first_debit, alice.state().hash());
        assert_ne!(first.identifier, second.identifier);
    }

    #[test]
    fn equal_payments_from_independent_accounts_credit_once_each() {
        let mut alice = account(1, 100);
        let mut bob = account(2, 200);
        let mut carol = account(3, 300);
        alice.mint(Value(10)).unwrap();
        bob.mint(Value(10)).unwrap();
        let recipient = carol.address(0);
        let first = alice
            .send(recipient, Value(4))
            .unwrap()
            .anchored(StateRoot([1; 32]));
        let second = bob
            .send(recipient, Value(4))
            .unwrap()
            .anchored(StateRoot([1; 32]));

        assert_ne!(first.identifier, second.identifier);
        carol.receive(&first, 1).unwrap();
        carol.receive(&second, 1).unwrap();
        assert_eq!(
            carol.receive(&first.anchored(StateRoot([2; 32])), 1),
            Err(BalanceError::AlreadyReceived)
        );
        assert_eq!(carol.balance(), Value(8));
    }
}
