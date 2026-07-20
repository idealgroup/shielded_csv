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
    resource::{
        id::{Address, ID, IDSeed, PrivateKey},
        value::Value,
    },
    state::{
        State,
        ledger::{self, Accumulator, Ledger},
    },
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
    /// The address coins are sent to.
    pub owner: Address,
    /// Account balance in the current account state.
    pub balance: Value,
    /// Identifiers of coins this account has received.
    pub received_coins: Vec<CoinId>,
    /// Identifiers of coins this account has sent.
    pub sent_coins: Vec<CoinId>,
    /// Ledger state.
    pub ledger_state: ledger::Accumulator,
}

impl AccountState {
    /// A fresh, zero-balance account for `id`/`privkey`, with its address
    /// blinded by `blind`.
    pub fn new(id: ID, privkey: PrivateKey, blind: u128, ledger_state: Accumulator) -> Self {
        Self {
            owner: Self::address(&privkey, blind),
            id,
            privkey,
            balance: Value::default(),
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            ledger_state,
        }
    }

    pub fn id(&self) -> ID {
        self.id
    }

    pub fn owner(&self) -> Address {
        self.owner
    }

    pub fn balance(&self) -> Value {
        self.balance
    }

    /// Derive the payment address for `privkey` blinded by `blind`.
    ///
    // TODO(review): not sure this address construction is in line with the
    // HackMD spec or correct in the Tachyon-style nullifier scheme. The spec's
    // Address is a (blindable) commitment to the account ID, and the nullifier
    // must be derived from the account state in a second-preimage-resistant way
    // to prevent Faerie-Gold — revisit whether hashing pubkey||blind here is the
    // right binding.
    pub fn address(privkey: &PrivateKey, blind: u128) -> Address {
        Address::derive(privkey.derive_pubkey(), blind)
    }

    pub fn new_privkey(&self, privkey: PrivateKey) -> Self {
        let mut new_state = self.clone();
        new_state.privkey = privkey;

        new_state
    }

    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        commit_account_state(&self.privkey, blind)
    }

    /// A hash of the account state, used to derive coin identifiers (ZKCoins
    /// `AccountState::hash`).
    pub fn hash(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(72);
        preimage.extend_from_slice(&self.owner.to_bytes());
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.privkey.derive_pubkey().to_bytes());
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

        assert_eq!(genesis_state.seed, account_state.id().randomness);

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

    fn account(secret: u128, blind: u128) -> AccountState {
        let ledger = Ledger::new();
        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(&secret.to_le_bytes());
        let seed = IDSeed(seed);
        let id = ID {
            randomness: seed,
            genesis_block_height: ledger.height(),
        };
        AccountState::new(id, seed.derive_privkey(), blind, ledger.accumulator())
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
    fn distinct_sends_have_distinct_coin_ids() {
        let mut alice = account(1, 100);
        let bob = account(2, 200);
        alice.mint(Value(10)).unwrap();
        let a = alice.send(bob.owner(), Value(1)).unwrap();
        let b = alice.send(bob.owner(), Value(1)).unwrap();
        assert_ne!(a.identifier, b.identifier);
    }
}
