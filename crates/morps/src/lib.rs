//! **The MORPS prover behind glass-core's [`AccountProver`]**
//! (`docs/morps.md` §8): [`MorpsProver`] proves each transition as a step of
//! MORPS's family `{A, P}` (`morps_scsv`) and decides its proofs with the
//! family's verifier. Each witness becomes a step in [`step`]; this module
//! decides the predecessors, proves the step and wraps the proof file.
//!
//! A transition that changes the core is opened by the caller's
//! `next_blind`, as with [`glass_core::relations::Mock`]; Exclude and
//! Disprove keep their input's blind. The prover draws no blind of its own.
//! Every prove method refuses a witness its step refuses, and Mint always.

pub mod network;
pub mod step;

pub use morps::KeyDir;

use std::{fmt, sync::Arc};

use glass_core::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::accumulator::ReceivedAbsence,
    parameters::SEND_SLOTS,
    relations::{
        AccountProver, Chain, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareWitness, Prepared},
        state_transition::{
            Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof,
            exclude::Exclusion,
        },
    },
};
use morps::{
    Clear, Error, Pads, Prover, ProverSeed, Setup, Verifier,
    app::{Filled, Step},
};
use morps_scsv::{A, LABEL, Network, P, Params};
use serde::{Deserialize, Serialize};

/// A MORPS proof file, an `A` or a `P`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof(pub Vec<u8>);

impl fmt::Debug for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Proof({} bytes)", self.0.len())
    }
}

/// The family's provers of `A` and `P` and its verifier, over one key
/// directory, bound to one network: its window `B`. A clone shares them;
/// two are equal when their family keys and windows are.
#[derive(Clone)]
pub struct MorpsProver(Arc<Inner>);

/// Which of the family's provers proves a step: `A`'s or `P`'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Account = 0,
    Prepare = 1,
}

struct Inner {
    rules: step::Rules,
    window: u32,
    key: [u8; 32],
    account: Prover<2, Clear>,
    prepare: Prover<1, Pads>,
    verifier: Verifier,
}

impl MorpsProver {
    /// The trusting setup of `keys` (`morps::Setup::new`: validating a
    /// directory is an install step), its provers and verifier bound to the
    /// network of the window `window`, MORPS's one network parameter
    /// (`docs/morps.md` §8): one key directory serves every window.
    ///
    /// # Errors
    ///
    /// [`Error::Key`] for a directory the setup refuses, or a window no
    /// network takes.
    pub fn new(keys: KeyDir, window: u32) -> Result<Self, Error> {
        let net = Network::new(window.into()).map_err(|e| Error::Key(e.to_string()))?;
        let setup = Setup::new(keys, LABEL)?;
        let params = net.params();
        let (account, prepare) = (setup.prover(A, &params)?, setup.prover(P, &params)?);
        Ok(Self(Arc::new(Inner {
            rules: step::Rules {
                params: Params::default(),
                net,
            },
            window,
            key: setup.key(),
            account,
            prepare,
            verifier: setup.verifier(&params)?,
        })))
    }

    /// The family key.
    pub fn key(&self) -> [u8; 32] {
        self.0.key
    }

    /// `role`'s proof of `step` over `children` with `seed`.
    fn prove(
        &self,
        role: Role,
        children: &[Option<&[u8]>],
        step: &Step,
        seed: [u8; 32],
    ) -> Result<Vec<u8>, RelationError> {
        let seed = ProverSeed::from_bytes(seed);
        match role {
            Role::Account => {
                let children = children.try_into().map_err(|_| refused())?;
                self.0.account.prove(children, step, seed)
            }
            Role::Prepare => {
                let children = children.try_into().map_err(|_| refused())?;
                self.0.prepare.prove(children, step, seed)
            }
        }
        .map_err(|_| refused())
    }

    /// `claimed`, opened by `blind`, proved by an `A` of `filled` over
    /// `children`.
    fn output(
        &self,
        claimed: AccountRecord,
        blind: u128,
        children: [Option<&Proof>; 2],
        filled: &Filled,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let children = children.map(|c| c.map(|p| p.0.as_slice()));
        let a = &self.0.account;
        a.check(children, &filled.step).map_err(|_| refused())?;
        let proof = self.prove(Role::Account, &children, &filled.step, seed)?;
        Ok(Account::from_transition(
            claimed,
            blind,
            Proof(proof),
            self.0.window,
        ))
    }

    /// `account` opens its proof's commitment. Its proof, the step's child,
    /// is not decided: it is the wallet's own, and over a child no verifier
    /// accepts the step's proof is one no verifier accepts
    /// (`morps::Prover::prove`). An incoming coin's prepare proof is
    /// someone else's, and is decided.
    fn opened(&self, account: &Account<Self>) -> Result<(), RelationError> {
        ensure(
            account.proof.commitment == account.state.commit(account.blind()),
            "account does not open its proof's commitment",
        )
    }
}

/// MORPS's refusal of a step its builder filled.
fn refused() -> RelationError {
    RelationError::Violated("the proof system refuses the step")
}

fn ensure(holds: bool, message: &'static str) -> Result<(), RelationError> {
    holds.then_some(()).ok_or(RelationError::Violated(message))
}

/// The family's key directory, every network's, as its file's bytes, and
/// its family key. MORPS's keygen draws nothing, so one MORPS revision gives
/// every party the same file (`docs/morps.md` §8).
///
/// # Errors
///
/// Any refusal of MORPS's keygen.
pub fn keygen() -> Result<(Vec<u8>, [u8; 32]), Error> {
    let keys = morps_scsv::family(&Params::default()).keygen()?;
    Ok((keys.encode(), keys.family_key()?))
}

/// The family key of the key directory file `bytes`.
///
/// # Errors
///
/// [`Error::Key`] for bytes that are not a key directory.
pub fn family_key(bytes: &[u8]) -> Result<[u8; 32], Error> {
    KeyDir::decode(bytes)?.family_key()
}

impl fmt::Debug for MorpsProver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MorpsProver")
            .field("key", &self.0.key)
            .field("window", &self.0.window)
            .finish_non_exhaustive()
    }
}

impl PartialEq for MorpsProver {
    fn eq(&self, other: &Self) -> bool {
        (self.0.key, self.0.window) == (other.0.key, other.0.window)
    }
}

impl Eq for MorpsProver {}

impl AccountProver for MorpsProver {
    type AccountProof = Proof;
    type PrepareProof = Proof;

    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let filled = step::genesis(&self.0.rules, &state, blind)?;
        self.output(state, blind, [None, None], &filled, seed)
    }

    fn mint(
        &self,
        _: Account<Self>,
        _: AccountRecord,
        _: u128,
        _: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        Err(RelationError::Violated("MORPS proves no mint"))
    }

    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coins: &[Coin; SEND_SLOTS],
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.opened(&state)?;
        let filled = step::send(&self.0.rules, &state, &claimed, coins, next_blind)?;
        let child = state.proof.relation();
        self.output(claimed, next_blind, [Some(child), None], &filled, seed)
    }

    fn exclude(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Exclusion,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.opened(&state)?;
        let filled = step::exclude(&self.0.rules, &state, &claimed, step)?;
        let child = state.proof.relation();
        self.output(claimed, state.blind(), [Some(child), None], &filled, seed)
    }

    fn disprove(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Disproof,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.opened(&state)?;
        let filled = step::disprove(&self.0.rules, &state, &claimed, step)?;
        let child = state.proof.relation();
        self.output(claimed, state.blind(), [Some(child), None], &filled, seed)
    }

    fn ratchet(
        &self,
        prepared: &Prepared<Self>,
        finalised: AccountRecord,
        blind: u128,
        ratcheted: AccountRecord,
        landing: &Landing,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        ensure(
            self.verify_prepared(prepared),
            "prepare proof does not verify",
        )?;
        let filled = step::ratchet(
            &self.0.rules,
            &prepared.statement,
            &finalised,
            blind,
            &ratcheted,
            landing,
            next_blind,
        )?;
        self.output(
            ratcheted,
            next_blind,
            [None, Some(&prepared.proof)],
            &filled,
            seed,
        )
    }

    fn receive(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coin: &SentCoin<Self>,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.opened(&state)?;
        ensure(
            self.verify_prepared(&coin.prepared),
            "coin's prepare proof does not verify",
        )?;
        let filled = step::receive(
            &self.0.rules,
            &state,
            &claimed,
            coin,
            &blind,
            absence,
            chain,
            next_blind,
        )?;
        let children = [Some(state.proof.relation()), Some(&coin.prepared.proof)];
        self.output(claimed, next_blind, children, &filled, seed)
    }

    fn receive_deposit(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        deposit: &DepositCoin,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.opened(&state)?;
        let filled = step::receive_deposit(
            &self.0.rules,
            &state,
            &claimed,
            deposit,
            &blind,
            absence,
            chain,
            next_blind,
        )?;
        let child = state.proof.relation();
        self.output(claimed, next_blind, [Some(child), None], &filled, seed)
    }

    fn prepare(
        &self,
        account: &Account<Self>,
        witness: &PrepareWitness,
        seed: [u8; 32],
    ) -> Result<Prepared<Self>, RelationError> {
        self.opened(account)?;
        let (statement, filled) = step::prepare(&self.0.rules, account, witness)?;
        let child = [Some(account.proof.relation().0.as_slice())];
        let p = &self.0.prepare;
        p.check(child, &filled.step).map_err(|_| refused())?;
        let proof = self.prove(Role::Prepare, &child, &filled.step, seed)?;
        Ok(Prepared {
            statement,
            uniqueness_window: self.0.window,
            proof: Proof(proof),
        })
    }

    /// The statement's window is this one, and the family's verifier
    /// accepts the proof as an `A` of its commitment.
    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
        proof.uniqueness_window == self.0.window
            && (self.0.verifier)
                .verify(&proof.relation().0, A, &proof.commitment.0)
                .is_ok()
    }

    /// The statement's window is this one, and the family's verifier
    /// accepts the proof as a `P` of the statement's digest.
    fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool {
        prepared.uniqueness_window == self.0.window
            && (self.0.verifier)
                .verify(&prepared.proof.0, P, &prepared.statement.digest())
                .is_ok()
    }

    fn uniqueness_window(&self) -> u32 {
        self.0.window
    }
}
