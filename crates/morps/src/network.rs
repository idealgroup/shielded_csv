//! **The prover a network runs** ([`NetworkProver`]): Mock or MORPS, as its
//! consensus names ([`ProofSystem`]), behind one [`AccountProver`] type, so
//! the wallet, the node and the browser wallet hold one concrete prover
//! whichever a network chose (`docs/morps.md` §8). Its proofs carry their
//! system ([`Kind`]); a prover of one system refuses, and never decides, a
//! proof of the other.

use glass_core::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::accumulator::ReceivedAbsence,
    parameters::{Consensus, ProofSystem, SEND_SLOTS},
    relations::{
        AccountProver, Chain, Mock, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareWitness, Prepared},
        state_transition::{
            Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof,
            exclude::Exclusion,
        },
    },
};
use morps::{Error, KeyDir};
use serde::{Deserialize, Serialize};

use crate::{MorpsProver, Proof};

/// A proof of one of the two systems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind<M, P> {
    Mock(M),
    Morps(P),
}

type AccountKind = Kind<<Mock as AccountProver>::AccountProof, Proof>;
type PrepareKind = Kind<<Mock as AccountProver>::PrepareProof, Proof>;

/// Mock, or MORPS over the network's key directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkProver {
    Mock(Mock),
    Morps(MorpsProver),
}

impl NetworkProver {
    /// The prover of `consensus`'s proof system at its window: Mock, or
    /// MORPS over the key directory file `keys` ([`KeyDir::decode`]).
    ///
    /// # Errors
    ///
    /// [`Error::Key`] under MORPS without `keys`, or with a directory whose
    /// family key is not the consensus's; any refusal of
    /// [`KeyDir::decode`] or [`MorpsProver::new`].
    pub fn new(consensus: &Consensus, keys: Option<&[u8]>) -> Result<Self, Error> {
        let window = consensus.uniqueness_window;
        match (consensus.proof_system, keys) {
            (ProofSystem::Mock, _) => Ok(Self::Mock(Mock {
                uniqueness_window: window,
            })),
            (ProofSystem::Morps(key), Some(keys)) => {
                // The family key first: a directory not the network's is
                // refused before any setup.
                let keys = KeyDir::decode(keys)?;
                if keys.family_key()? != key {
                    return Err(Error::Key("the key directory is not the network's".into()));
                }
                Ok(Self::Morps(MorpsProver::new(keys, window)?))
            }
            (ProofSystem::Morps(_), None) => {
                Err(Error::Key("a MORPS network needs its key directory".into()))
            }
        }
    }
}

/// A prover of one system, and its place in [`Kind`].
trait Arm: AccountProver {
    fn account_proof(proof: &AccountKind) -> Option<&Self::AccountProof>;
    fn prepare_proof(proof: &PrepareKind) -> Option<&Self::PrepareProof>;
    fn account_kind(proof: Self::AccountProof) -> AccountKind;
    fn prepare_kind(proof: Self::PrepareProof) -> PrepareKind;
}

impl Arm for Mock {
    fn account_proof(proof: &AccountKind) -> Option<&Self::AccountProof> {
        match proof {
            Kind::Mock(proof) => Some(proof),
            Kind::Morps(_) => None,
        }
    }
    fn prepare_proof(proof: &PrepareKind) -> Option<&Self::PrepareProof> {
        match proof {
            Kind::Mock(proof) => Some(proof),
            Kind::Morps(_) => None,
        }
    }
    fn account_kind(proof: Self::AccountProof) -> AccountKind {
        Kind::Mock(proof)
    }
    fn prepare_kind(proof: Self::PrepareProof) -> PrepareKind {
        Kind::Mock(proof)
    }
}

impl Arm for MorpsProver {
    fn account_proof(proof: &AccountKind) -> Option<&Self::AccountProof> {
        match proof {
            Kind::Morps(proof) => Some(proof),
            Kind::Mock(_) => None,
        }
    }
    fn prepare_proof(proof: &PrepareKind) -> Option<&Self::PrepareProof> {
        match proof {
            Kind::Morps(proof) => Some(proof),
            Kind::Mock(_) => None,
        }
    }
    fn account_kind(proof: Self::AccountProof) -> AccountKind {
        Kind::Morps(proof)
    }
    fn prepare_kind(proof: Self::PrepareProof) -> PrepareKind {
        Kind::Morps(proof)
    }
}

fn other_system() -> RelationError {
    RelationError::Violated("a proof of another proof system")
}

fn proof_in<Q: Arm>(
    proof: &AccountValidityProof<NetworkProver>,
) -> Option<AccountValidityProof<Q>> {
    Q::account_proof(proof.relation()).map(|relation| proof.with_relation::<Q>(relation.clone()))
}

fn account_in<Q: Arm>(account: &Account<NetworkProver>) -> Result<Account<Q>, RelationError> {
    let proof = proof_in::<Q>(&account.proof).ok_or_else(other_system)?;
    Ok(Account::new(account.state.clone(), account.blind(), proof))
}

fn account_of<Q: Arm>(account: Account<Q>) -> Account<NetworkProver> {
    let relation = Q::account_kind(account.proof.relation().clone());
    let (proof, blind) = (account.proof.with_relation(relation), account.blind());
    Account::new(account.state, blind, proof)
}

fn prepared_in<Q: Arm>(prepared: &Prepared<NetworkProver>) -> Option<Prepared<Q>> {
    Some(Prepared {
        statement: prepared.statement,
        uniqueness_window: prepared.uniqueness_window,
        proof: Q::prepare_proof(&prepared.proof)?.clone(),
    })
}

fn prepared_of<Q: Arm>(prepared: Prepared<Q>) -> Prepared<NetworkProver> {
    Prepared {
        statement: prepared.statement,
        uniqueness_window: prepared.uniqueness_window,
        proof: Q::prepare_kind(prepared.proof),
    }
}

fn coin_in<Q: Arm>(coin: &SentCoin<NetworkProver>) -> Result<SentCoin<Q>, RelationError> {
    Ok(SentCoin {
        prepared: prepared_in(&coin.prepared).ok_or_else(other_system)?,
        coin: coin.coin,
        opening: coin.opening.clone(),
        landing: coin.landing.clone(),
    })
}

/// `$body` with `$p` the prover of either system.
macro_rules! each {
    ($self:expr, $p:ident => $body:expr) => {
        match $self {
            NetworkProver::Mock($p) => $body,
            NetworkProver::Morps($p) => $body,
        }
    };
}

impl AccountProver for NetworkProver {
    type AccountProof = AccountKind;
    type PrepareProof = PrepareKind;

    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        each!(self, p => Ok(account_of(p.genesis(state, blind, seed)?)))
    }

    fn mint(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        each!(self, p => Ok(account_of(p.mint(account_in(&state)?, claimed, next_blind, seed)?)))
    }

    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coins: &[Coin; SEND_SLOTS],
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        each!(self, p => Ok(account_of(p.send(account_in(&state)?, claimed, coins, next_blind, seed)?)))
    }

    fn exclude(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Exclusion,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        each!(self, p => Ok(account_of(p.exclude(account_in(&state)?, claimed, step, seed)?)))
    }

    fn disprove(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Disproof,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        each!(self, p => Ok(account_of(p.disprove(account_in(&state)?, claimed, step, seed)?)))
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
        each!(self, p => {
            let prepared = prepared_in(prepared).ok_or_else(other_system)?;
            let account = p.ratchet(&prepared, finalised, blind, ratcheted, landing, next_blind, seed)?;
            Ok(account_of(account))
        })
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
        each!(self, p => {
            let (state, coin) = (account_in(&state)?, coin_in(coin)?);
            let account = p.receive(state, claimed, &coin, blind, absence, chain, next_blind, seed)?;
            Ok(account_of(account))
        })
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
        each!(self, p => {
            let state = account_in(&state)?;
            let account =
                p.receive_deposit(state, claimed, deposit, blind, absence, chain, next_blind, seed)?;
            Ok(account_of(account))
        })
    }

    fn prepare(
        &self,
        account: &Account<Self>,
        witness: &PrepareWitness,
        seed: [u8; 32],
    ) -> Result<Prepared<Self>, RelationError> {
        each!(self, p => Ok(prepared_of(p.prepare(&account_in(account)?, witness, seed)?)))
    }

    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
        each!(self, p => proof_in(proof).is_some_and(|proof| p.verify_account(&proof)))
    }

    fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool {
        each!(self, p => prepared_in(prepared).is_some_and(|prepared| p.verify_prepared(&prepared)))
    }

    fn uniqueness_window(&self) -> u32 {
        each!(self, p => p.uniqueness_window())
    }
}
