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
        coin::{self, Coin, CoinId, coin_identifier},
        sigil::{self, AccountStateCommitment, Sigil},
    },
    ledger::StateRoot,
    poseidon::hash_bytes,
    resource::{
        id::{Address, ID, IDSeed, PrivateKey, PublicKey},
        value::Value,
    },
    state::{State, ledger::Validator},
};

/// Why a balance operation was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceError {
    /// Spending more than the account holds.
    InsufficientBalance,
    /// Receiving a coin would overflow the balance.
    Overflow,
    /// The coin is addressed to a different account.
    WrongRecipient,
    /// The coin was already received by this account.
    AlreadyReceived,
}

impl std::fmt::Display for BalanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            BalanceError::InsufficientBalance => "insufficient balance",
            BalanceError::Overflow => "balance overflow",
            BalanceError::WrongRecipient => "coin is addressed to a different account",
            BalanceError::AlreadyReceived => "coin already received",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for BalanceError {}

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

/// The committed account state: the data that is persisted and proven.
///
/// It deliberately excludes wallet-only material such as the private key — that
/// lives on [`Account`], which owns one of these (the same split as ZKCoins'
/// `AccountState` vs `ClientAccount`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountState {
    /// The address coins are sent to.
    pub owner: Address,
    /// The account's current public key.
    pub public_key: PublicKey,
    /// Account balance in the current account state.
    pub balance: Value,
    /// Identifiers of coins this account has received.
    pub received_coins: Vec<CoinId>,
    /// Identifiers of coins this account has sent.
    pub sent_coins: Vec<CoinId>,
    /// The ledger root this account state is anchored to.
    pub ledger_state: StateRoot,
}

impl AccountState {
    pub fn owner(&self) -> Address {
        self.owner
    }

    pub fn balance(&self) -> Value {
        self.balance
    }

    /// Commitment to this account state, hidden by `blind`: a Poseidon hash
    /// binding every committed field — the owner, the current (post-transition)
    /// public key, the balance, both coin lists, and the ledger anchor. This is
    /// the value a [`Sigil`] signs, and the value a state-transition proof will
    /// eventually open.
    ///
    /// The coin lists are count-prefixed so the boundary between them is
    /// unambiguous; the total input is length-prefixed by the hash itself.
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        let coins = self.received_coins.len() + self.sent_coins.len();
        let mut preimage = Vec::with_capacity(32 + 32 + 8 + 16 + 66 + 2 * 4 + coins * 32);
        preimage.extend_from_slice(&self.owner.to_bytes());
        preimage.extend_from_slice(&self.public_key.to_bytes());
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&blind.to_le_bytes());
        preimage.extend_from_slice(&self.ledger_state.commitment_bytes());
        for list in [&self.received_coins, &self.sent_coins] {
            preimage.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for id in list.iter() {
                preimage.extend_from_slice(id);
            }
        }
        AccountStateCommitment(hash_bytes(&preimage))
    }

    /// A hash of the account state, used to derive coin identifiers (ZKCoins
    /// `AccountState::hash`).
    pub fn hash(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(72);
        preimage.extend_from_slice(&self.owner.to_bytes());
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.public_key.to_bytes());
        sha256::Hash::hash(&preimage).to_byte_array()
    }

    /// Credit `amount` to the balance out of thin air — a bootstrap for the demo
    /// until there is a real deposit/bridge. Checked against overflow.
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.balance = self
            .balance
            .checked_add(amount)
            .ok_or(BalanceError::Overflow)?;
        Ok(())
    }

    /// Spend `amount` to `recipient`, debiting the balance and returning the
    /// coin. Its identifier binds to the post-debit account-state hash and the
    /// coin's index (ZKCoins construction).
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        self.balance = self
            .balance
            .checked_sub(amount)
            .ok_or(BalanceError::InsufficientBalance)?;
        let index = self.sent_coins.len() as u32;
        let identifier = coin_identifier(self.hash(), index);
        self.sent_coins.push(identifier);
        Ok(Coin {
            identifier,
            recipient,
            amount,
        })
    }

    /// Receive a coin addressed to this account, crediting the balance. Rejects
    /// a coin for another account or one already received.
    pub fn receive(&mut self, coin: &Coin) -> Result<(), BalanceError> {
        if coin.recipient != self.owner {
            return Err(BalanceError::WrongRecipient);
        }
        if self.received_coins.contains(&coin.identifier) {
            return Err(BalanceError::AlreadyReceived);
        }
        self.balance = self
            .balance
            .checked_add(coin.amount)
            .ok_or(BalanceError::Overflow)?;
        self.received_coins.push(coin.identifier);
        Ok(())
    }
}

/// A client's account: the wallet-side wrapper that owns the private key, the
/// account ID, and the committed [`AccountState`]. Mirrors ZKCoins'
/// `ClientAccount`: the key and ID are not part of the proven state, so they
/// live here rather than on [`AccountState`].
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
    /// A fresh, zero-balance account for `id`/`privkey`, with its address
    /// blinded by `blind`.
    pub fn new(id: ID, privkey: PrivateKey, blind: u128, ledger_state: StateRoot) -> Self {
        let public_key = privkey.derive_pubkey();
        let state = AccountState {
            owner: Self::address(public_key, blind),
            public_key,
            balance: Value::default(),
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            ledger_state,
        };
        Self {
            id,
            privkey,
            blind,
            state,
        }
    }

    /// Derive the payment address for `public_key` blinded by `blind`.
    ///
    // TODO(review): not sure this address construction is in line with the
    // HackMD spec or correct in the Tachyon-style nullifier scheme. The spec's
    // Address is a (blindable) commitment to the account ID, and the nullifier
    // must be derived from the account state in a second-preimage-resistant way
    // to prevent Faerie-Gold — revisit whether hashing pubkey||blind here is the
    // right binding.
    pub fn address(public_key: PublicKey, blind: u128) -> Address {
        Address::derive(public_key, blind)
    }

    pub fn id(&self) -> ID {
        self.id
    }

    pub fn owner(&self) -> Address {
        self.state.owner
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

    /// Receive a coin addressed to this account.
    pub fn receive(&mut self, coin: &Coin) -> Result<(), BalanceError> {
        self.state.receive(coin)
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
        // TODO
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
        assert!(sigil_uniqueness_proof.verify());

        (StateTransitionProof::Finalise, validator.ledger().root())
    }
}

impl State for AccountState {
    type Genesis = GenesisAccount;
    type GenesisClaim = (Sigil, sigil::InclusionProof, u128);
    type Claim = Coin;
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

        // The account state must commit to the genesis key.
        assert_eq!(
            account_state.public_key,
            genesis_state.seed.derive_privkey().derive_pubkey()
        );

        assert_eq!(
            sigil.pubkey,
            genesis_state.seed.derive_privkey().derive_pubkey()
        );

        assert!(sigil_inclusion_proof.verify());

        StateTransitionProof::Genesis
    }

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

        if claim.recipient() == self.owner {
            // Incoming coin
            assert!(coin_validity_proof.verify());
            self.receive(claim).expect("valid incoming coin");

            // TODO:
            // Advance account.ledger_state to max(account.ledger_state, coin.ledger_state)
            // and assert that they are in the same fork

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
    use super::*;

    fn account(secret: u128, blind: u128) -> Account {
        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(&secret.to_le_bytes());
        let seed = IDSeed(seed);
        let id = ID {
            randomness: seed,
            genesis_block_height: crate::ledger::BlockHeight(0),
        };
        Account::new(id, seed.derive_privkey(), blind, StateRoot::empty())
    }

    #[test]
    fn mint_send_receive_moves_balance() {
        let mut alice = account(1, 100);
        let mut bob = account(2, 200);

        alice.mint(Value(10)).unwrap();
        assert_eq!(alice.balance(), Value(10));

        let coin = alice.send(bob.owner(), Value(3)).unwrap();
        assert_eq!(alice.balance(), Value(7));
        assert_eq!(coin.amount, Value(3));
        assert_eq!(coin.recipient(), bob.owner());

        bob.receive(&coin).unwrap();
        assert_eq!(bob.balance(), Value(3));
    }

    #[test]
    fn send_rejects_overspend() {
        let mut alice = account(1, 100);
        let bob = account(2, 200);
        alice.mint(Value(5)).unwrap();
        assert_eq!(
            alice.send(bob.owner(), Value(6)),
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
        let coin = alice.send(bob.owner(), Value(4)).unwrap();

        // A coin for Bob cannot be received by Mallory.
        assert_eq!(mallory.receive(&coin), Err(BalanceError::WrongRecipient));
        // Bob receives it once...
        bob.receive(&coin).unwrap();
        // ...but not twice.
        assert_eq!(bob.receive(&coin), Err(BalanceError::AlreadyReceived));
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
        s.ledger_state.non_inclusion = Some(crate::poseidon::ZERO_DIGEST);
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
        let a = alice.send(bob.owner(), Value(1)).unwrap();
        let b = alice.send(bob.owner(), Value(1)).unwrap();
        assert_ne!(a.identifier, b.identifier);
    }
}
