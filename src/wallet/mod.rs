//! A minimal client wallet over a real [`AccountState`].
//!
//! The wallet is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It owns a BIP32 master seed and a
//! real account state (balance + coins), and mirrors ZeroSync's ZKCoins/Coins
//! wallet: `send` debits a real balance, produces a [`Coin`] for the recipient,
//! signs the account-state transition as a [`Transaction`], and POSTs it.
//!
//! Two keys derive from the seed: a *stable* identity key (BIP32 child 0) whose
//! blinded hash is the account's receiving [`Address`], and a rotating
//! *ephemeral* key (child `index + 1`) that nullifies each on-chain transition.
//! Sending bumps the index; the identity/address never changes, so others can
//! keep paying the same address. State is persisted as a bincode keyfile.

use rand::{RngExt, rngs::StdRng};
use serde::{Deserialize, Serialize};

use crate::account::{AccountState, BalanceError};
use crate::claim::coin::Coin;
use crate::claim::sigil::AccountStateCommitment;
use crate::ledger::StateRoot;
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof};
use crate::resource::id::{Address, IDSeed, PrivateKey};
use crate::resource::value::Value;
use crate::transaction::{Transaction, TxProof};

pub mod client;

pub use client::PublisherClient;

/// BIP32 child index reserved for the stable identity key (the receiving
/// address); ephemeral keys use children `index + 1`.
const IDENTITY_CHILD: u32 = 0;

/// A client wallet: a BIP32 seed plus a real [`AccountState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wallet {
    seed: [u8; 32],
    /// Ephemeral rotation counter (the current ephemeral key is child
    /// `index + 1`).
    index: u32,
    /// Blinding factor opening the receiving address.
    blind: u128,
    /// The nullifier of the last published transition, if any — what a
    /// `confirm` checks landed on the ledger.
    last_nullifier: Option<[u8; 32]>,
    /// The SMT-history leaf count at the anchored `ledger_state` — the
    /// position the anchor's `smt_history` root commits to. A new root is
    /// only trusted if it proves an append-only extension from here.
    anchor_history_leaves: u64,
    state: AccountState,
}

/// The persisted form of a wallet (the recoverable/mutable fields; the address
/// and keys are re-derived on load).
#[derive(Serialize, Deserialize)]
struct Persisted {
    seed: [u8; 32],
    index: u32,
    blind: u128,
    balance: u64,
    received_coins: Vec<[u8; 32]>,
    sent_coins: Vec<[u8; 32]>,
    /// The ledger root the account state is anchored to — part of the
    /// committed state, so it must survive reloads.
    ledger_state: StateRoot,
    /// The nullifier of the last published transition, if any.
    last_nullifier: Option<[u8; 32]>,
    /// SMT-history leaf count at the anchored ledger root.
    #[serde(default)]
    anchor_history_leaves: u64,
}

impl Wallet {
    /// A wallet with a fresh random seed and zero balance.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::build(
            rng.random(),
            0,
            rng.random(),
            Value::default(),
            Vec::new(),
            Vec::new(),
            StateRoot::empty(),
            None,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        seed: [u8; 32],
        index: u32,
        blind: u128,
        balance: Value,
        received_coins: Vec<[u8; 32]>,
        sent_coins: Vec<[u8; 32]>,
        ledger_state: StateRoot,
        last_nullifier: Option<[u8; 32]>,
        anchor_history_leaves: u64,
    ) -> Self {
        let master = IDSeed(seed).master_xpriv();
        let owner = Address::derive(
            PrivateKey::derive(&master, IDENTITY_CHILD).derive_pubkey(),
            blind,
        );
        let public_key = PrivateKey::derive(&master, index + 1).derive_pubkey();
        let state = AccountState {
            owner,
            public_key,
            balance,
            received_coins,
            sent_coins,
            ledger_state,
        };
        Self {
            seed,
            index,
            blind,
            last_nullifier,
            anchor_history_leaves,
            state,
        }
    }

    /// The account's stable receiving address.
    pub fn address(&self) -> Address {
        self.state.owner
    }

    /// The current balance.
    pub fn balance(&self) -> Value {
        self.state.balance
    }

    /// The current ephemeral private key (nullifies the next transition).
    fn ephemeral_privkey(&self) -> PrivateKey {
        PrivateKey::derive(&IDSeed(self.seed).master_xpriv(), self.index + 1)
    }

    /// The nullifier the *next* [`Self::send`] will spend: the current
    /// ephemeral public key. Lets a caller fetch proofs for the upcoming
    /// transition before building it.
    pub fn next_nullifier(&self) -> [u8; 32] {
        self.ephemeral_privkey().derive_pubkey().to_bytes()
    }

    /// The SMT-history leaf count the current anchor commits to (0 before the
    /// wallet has ever anchored to a real root).
    pub fn anchor_history_leaves(&self) -> u64 {
        self.anchor_history_leaves
    }

    /// Whether the wallet has anchored to a root with real history yet — i.e.
    /// the next root it accepts must chain from it (vs. trust-on-first-use).
    /// An anchor at zero SMT-history leaves (the empty ledger) is not yet a
    /// chainable point — there is no history to extend from.
    pub fn is_anchored(&self) -> bool {
        self.anchor_history_leaves > 0
    }

    /// Set the anchor root directly, without a consistency check (the caller
    /// vouches for it). Trust-on-first-use / pre-consistency path; prefer
    /// [`Self::try_advance_anchor`] once a consistency proof is available.
    pub fn anchor_ledger_state(&mut self, root: StateRoot) {
        self.state.ledger_state = root;
    }

    /// Advance the account's trusted anchor to `new_root` (at
    /// `new_history_leaves` SMT-history leaves), but only if it is a genuine
    /// append-only successor of the current anchor — so an untrusted server
    /// cannot feed the wallet a stale or forged root.
    ///
    /// - First anchor ([`Self::is_anchored`] is `false`): trust-on-first-use,
    ///   accepted on the caller's signature check alone.
    /// - Same `smt_history` root: a no-op success (no new blocks since).
    /// - Otherwise: `consistency` must prove `new_root.smt_history` extends the
    ///   anchor's `smt_history` (see [`MmrAccumulator::verify_consistency`]).
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    ///
    /// Note `new_history_leaves` is a plain server-supplied count, not
    /// cryptographically bound to `new_root` (an MMR root implies its size but
    /// nothing here checks it). A wrong count is a *liveness* hazard, not a
    /// forgery: the next advance's consistency proof is generated for that
    /// count, so a wrong one simply fails to reconstruct this wallet's pinned
    /// (true) anchor root and the chain stalls — it can never advance the wallet
    /// to a root it hasn't re-verified. Binding the count (e.g. signing it into
    /// the root) is future work.
    pub fn try_advance_anchor(
        &mut self,
        new_root: StateRoot,
        new_history_leaves: u64,
        consistency: Option<&MmrConsistencyProof>,
    ) -> Result<(), WalletError> {
        if self.is_anchored() {
            match (self.state.ledger_state.smt_history, new_root.smt_history) {
                (Some(prev), Some(new)) if prev != new => {
                    let ok = consistency.is_some_and(|proof| {
                        MmrAccumulator::verify_consistency(&new, &prev, proof)
                    });
                    if !ok {
                        return Err(WalletError::UnchainableRoot);
                    }
                }
                (Some(_), Some(_)) => {} // unchanged root
                // Anchored means the prior root had `smt_history`; a new root
                // that dropped it cannot be chained.
                _ => return Err(WalletError::UnchainableRoot),
            }
        }
        self.state.ledger_state = new_root;
        self.anchor_history_leaves = new_history_leaves;
        Ok(())
    }

    /// Credit `amount` to the balance (bootstrap mint — no bridge yet).
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.state.mint(amount)
    }

    /// Receive a coin addressed to this wallet.
    pub fn receive(&mut self, coin: &Coin) -> Result<(), BalanceError> {
        self.state.receive(coin)
    }

    /// Spend `amount` to `recipient`: debits the balance and returns the coin
    /// (to hand to the recipient) plus the signed [`Transaction`] (the
    /// account-state transition) to publish. Advances the ephemeral key.
    pub fn send(
        &mut self,
        recipient: Address,
        amount: Value,
    ) -> Result<(Coin, Transaction), BalanceError> {
        let coin = self.state.send(recipient, amount)?;
        // The key being nullified is the current ephemeral key; rotate *before*
        // committing, so the new state's commitment binds the next key.
        let nullified_key = self.ephemeral_privkey();
        self.index += 1;
        self.state.public_key = self.ephemeral_privkey().derive_pubkey();
        // Sign the new account state's commitment with the nullified key.
        let sigil = nullified_key.sign_account_state(&self.commitment());
        self.last_nullifier = Some(sigil.nullifier());
        let tx = Transaction::new(sigil, TxProof);
        Ok((coin, tx))
    }

    /// The nullifier of the last published transition, if any — what a
    /// `confirm` checks landed on the ledger.
    pub fn last_nullifier(&self) -> Option<[u8; 32]> {
        self.last_nullifier
    }

    /// Commitment to the current account state, signed by the sigil.
    fn commitment(&self) -> AccountStateCommitment {
        self.state.commit(self.blind)
    }

    /// Serialise for keyfile storage.
    pub fn to_keyfile(&self) -> Vec<u8> {
        let persisted = Persisted {
            seed: self.seed,
            index: self.index,
            blind: self.blind,
            balance: self.state.balance.0,
            received_coins: self.state.received_coins.clone(),
            sent_coins: self.state.sent_coins.clone(),
            ledger_state: self.state.ledger_state,
            last_nullifier: self.last_nullifier,
            anchor_history_leaves: self.anchor_history_leaves,
        };
        bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("wallet serialises")
    }

    /// Parse a wallet from its keyfile bytes.
    pub fn from_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        let (p, _): (Persisted, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard())
                .map_err(|_| WalletError::BadKeyfile)?;
        Ok(Self::build(
            p.seed,
            p.index,
            p.blind,
            Value(p.balance),
            p.received_coins,
            p.sent_coins,
            p.ledger_state,
            p.last_nullifier,
            p.anchor_history_leaves,
        ))
    }
}

/// A coin handoff code: everything the recipient needs to receive a payment,
/// as a single copy-pasteable string (hex of the bincode encoding). Carries
/// the coin (identifier + amount) plus the sender's nullifier so the
/// recipient can verify the spend landed before crediting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinCode {
    pub identifier: [u8; 32],
    pub amount: u64,
    /// The nullifier of the sender's transition that emitted the coin.
    pub nullifier: [u8; 32],
}

impl std::fmt::Display for CoinCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("coin code serialises");
        f.write_str(&hex::encode(bytes))
    }
}

impl std::str::FromStr for CoinCode {
    type Err = WalletError;

    fn from_str(s: &str) -> Result<Self, WalletError> {
        let bytes = hex::decode(s.trim()).map_err(|_| WalletError::BadCoinCode)?;
        let (code, read): (Self, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                .map_err(|_| WalletError::BadCoinCode)?;
        if read != bytes.len() {
            return Err(WalletError::BadCoinCode);
        }
        Ok(code)
    }
}

/// Errors from wallet key handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletError {
    /// The keyfile was not a valid serialised wallet.
    BadKeyfile,
    /// The string was not a valid coin handoff code.
    BadCoinCode,
    /// A new ledger root could not be proven to extend the wallet's trusted
    /// anchor (stale, forged, or missing consistency proof).
    UnchainableRoot,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::BadKeyfile => write!(f, "keyfile is not a valid wallet"),
            WalletError::BadCoinCode => write!(f, "not a valid coin code"),
            WalletError::UnchainableRoot => write!(
                f,
                "the ledger root does not provably extend the wallet's trusted anchor"
            ),
        }
    }
}

impl std::error::Error for WalletError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(secret: u8) -> Wallet {
        Wallet::build(
            [secret; 32],
            0,
            secret as u128,
            Value::default(),
            Vec::new(),
            Vec::new(),
            StateRoot::empty(),
            None,
            0,
        )
    }

    #[test]
    fn keyfile_round_trips_with_balance() {
        let mut w = wallet(7);
        w.mint(Value(10)).unwrap();
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.balance(), Value(10));
    }

    #[test]
    fn address_is_stable_across_sends() {
        let mut w = wallet(1);
        let addr = w.address();
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();
        w.send(recipient, Value(3)).unwrap();
        w.send(recipient, Value(3)).unwrap();
        // The receiving address never changes, even as the ephemeral key rotates.
        assert_eq!(w.address(), addr);
        assert_eq!(w.balance(), Value(4));
    }

    #[test]
    fn send_produces_distinct_nullifiers_and_a_coin() {
        let mut alice = wallet(1);
        let mut bob = wallet(2);
        alice.mint(Value(10)).unwrap();

        let (coin_a, tx_a) = alice.send(bob.address(), Value(3)).unwrap();
        let (_, tx_b) = alice.send(bob.address(), Value(2)).unwrap();
        // Each send nullifies a fresh key.
        assert_ne!(tx_a.sigil.nullifier(), tx_b.sigil.nullifier());

        // The recipient can receive the coin.
        bob.receive(&coin_a).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(alice.balance(), Value(5));
    }

    #[test]
    fn sigil_commits_to_the_post_send_state() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        // The signed commitment opens to the wallet's state *after* the send:
        // post-debit, with the rotated (next) ephemeral key bound in.
        assert_eq!(tx.sigil.msg, w.state.commit(w.blind));
        // It is hidden by the wallet's blind — a different opening fails.
        assert_ne!(tx.sigil.msg, w.state.commit(w.blind ^ 1));
    }

    #[test]
    fn ledger_anchor_binds_the_commitment_and_persists() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let root = StateRoot {
            inclusion: None,
            non_inclusion: Some([9u8; 32]),
            smt_history: None,
        };
        w.anchor_ledger_state(root);

        // The anchored send's nullifier is known in advance, and its sigil
        // commits to the anchored state.
        let expected_nullifier = w.next_nullifier();
        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(tx.sigil.nullifier(), expected_nullifier);
        // ...and is remembered for a later `confirm`.
        assert_eq!(w.last_nullifier(), Some(expected_nullifier));
        assert_eq!(tx.sigil.msg, w.state.commit(w.blind));

        // A different anchor opens to a different commitment.
        let mut other = w.clone();
        other.anchor_ledger_state(StateRoot::empty());
        assert_ne!(tx.sigil.msg, other.state.commit(other.blind));

        // The anchor survives the keyfile round-trip.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.state.ledger_state, root);
    }

    #[test]
    fn coin_codes_round_trip_and_reject_garbage() {
        let code = CoinCode {
            identifier: [7u8; 32],
            amount: 42,
            nullifier: [9u8; 32],
        };
        assert_eq!(code.to_string().parse::<CoinCode>().unwrap(), code);
        assert!("not hex".parse::<CoinCode>().is_err());
        // Trailing data must not decode.
        assert!(format!("{code}00").parse::<CoinCode>().is_err());
    }

    #[test]
    fn anchor_advances_only_on_a_valid_consistency_proof() {
        use crate::claim::sigil::encode_bundle;
        use crate::ledger::{FullState, Ledger, LedgerConfig, WindowQueries};
        use crate::testing::sigil;

        // A ledger produces the roots + consistency proofs a client chains on.
        let mut ledger = Ledger::<FullState>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        let root1 = ledger.root();
        let leaves1 = ledger.history_leaf_count();

        let mut w = wallet(1);
        // First anchor: trust-on-first-use, no proof needed.
        w.try_advance_anchor(root1, leaves1, None).unwrap();
        assert_eq!(w.state.ledger_state, root1);
        assert_eq!(w.anchor_history_leaves(), leaves1);

        // Ledger advances two blocks.
        ledger.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [encode_bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let leaves3 = ledger.history_leaf_count();
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();

        // Without the proof (or with a wrong one), the new root is refused.
        assert_eq!(
            w.clone().try_advance_anchor(root3, leaves3, None),
            Err(WalletError::UnchainableRoot)
        );
        // A forged root that the proof does not attest is refused.
        let mut forged = root3;
        forged.smt_history = Some([9u8; 32]);
        assert_eq!(
            w.clone().try_advance_anchor(forged, leaves3, Some(&proof)),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, advances the anchor.
        w.try_advance_anchor(root3, leaves3, Some(&proof)).unwrap();
        assert_eq!(w.state.ledger_state, root3);
        assert_eq!(w.anchor_history_leaves(), leaves3);
    }

    #[test]
    fn send_rejects_overspend() {
        let mut w = wallet(1);
        w.mint(Value(2)).unwrap();
        assert_eq!(
            w.send(wallet(2).address(), Value(5)).err(),
            Some(BalanceError::InsufficientBalance)
        );
    }
}
