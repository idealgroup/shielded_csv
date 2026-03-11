use crate::{account::Tachygram, state::State};

pub struct Ledger {
    accumulator: Accumulator,
    tachygrams: Vec<Tachygram>,
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            accumulator: Accumulator,
            tachygrams: vec![],
        }
    }

    pub fn add_tachygram(&mut self, tachygram: Tachygram) {
        self.tachygrams.push(tachygram.clone());
        self.accumulator.add_tachygram(tachygram);
    }

    pub fn accumulator(&self) -> Accumulator {
        self.accumulator
    }
}

#[derive(Debug, PartialEq, Clone, Copy, PartialOrd)]
pub struct Accumulator;

impl Accumulator {
    pub fn add_tachygram(&mut self, tachygram: Tachygram) {}
}

impl State for Ledger {
    type Claim = Tachygram;

    fn check_claim(&self, claim: &Self::Claim) {
        // - check tachygram has a valid signature

        assert!(claim.verify());
        // - check ω < ω_ledger, i.e. tachygram commits to an earlier ledger state
        //   that is not from a different fork
        assert!(claim.msg.0 <= self.accumulator);
    }

    fn prove_validity(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::ValidityProof {
        todo!()
    }

    fn prove_uniqueness(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        // - exists σ^{old}.P signature over σ at time t_0
        // - exists σ.P signature over σ' at time t_1
        // - σ.P non-inclusion proof in ledger between t_0, t_1
        // - output σ'.uniqueness_proof

        todo!()
    }
}
