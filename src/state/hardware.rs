use rand::{RngExt, rngs::StdRng};

use crate::{
    claim::{
        note::Note,
        tachygram::{AccountStateCommitment, Tachygram, WellFormationProof},
    },
    state::{
        State,
        account::StateTransitionProof,
        ledger::{Accumulator, Ledger},
    },
};

/// Monotonic counter
#[derive(Debug, Clone, Copy, Default)]
pub struct Nonce(u64);

impl Nonce {
    pub fn inner(&self) -> u64 {
        self.0
    }

    pub fn increment(&mut self) {
        self.0 += 1;
    }
}

/// Attestation by issuer of hardware
#[derive(Debug, Clone, Copy)]
pub struct Attestation(u128);

#[derive(Debug, Clone)]
/// Proof that a given `PubKey` is not revoked in some ledger state
pub struct NonRevocationProof(PublicKey, Accumulator);

/// TODO refactor to move state from `Firmware` onto host
pub struct Host {
    hardware: Hardware,
}

pub struct Hardware {
    /// Attestation by issuer of hardware. This is hard-coded in the hardware.
    /// Signature over `private_key` by trusted authority.
    attestation: Attestation,
    /// Private key hard-coded in the hardware.
    /// Root key, signs output of firmware.
    private_key: PrivateKey,
    /// Public key hard-coded in the hardware.
    public_key: PublicKey,
    /// Programmable firmware loaded on the hardware.
    /// The programme output is signed by the hardware's `private_key`.
    pub firmware: Firmware,
}

#[derive(Debug, Clone)]
/// Zero-knowledge proof of hardware claim, concealing the pubkey.
/// The proof relation also includes attestation and non-membership in the
/// revocation list.
pub struct HardwareProof {
    /// Signature over pubkey by issuing authority
    /// Conceptually, this is a device-bound credential
    /// [pub input] issuer pubkey
    pub attestation: Attestation,
    /// [private input] Long-lived key in the hardware
    pub pubkey: PublicKey,
    /// Signature of pubkey over nonce and account state cm
    pub signature: Signature,
    pub nonce: Nonce,
    pub non_revocation_proof: NonRevocationProof,
}

/// Programmable firmware loaded on the hardware via secure boot process.
/// Need to store incoming coin until it is finalised, so we can revert it
pub struct Firmware {
    /// A monotonic counter.
    nonce: Nonce,
    /// The latest account state commitment signed by the hardware.
    /// This is programmable.
    account_state_cm: AccountStateCommitment,
    /// The maximum off-chain payment depth that this recipient will accept.
    /// TODO max_revocation_list_age? Is this the same as max_preconf_depth?
    max_preconf_depth: u64,
    /// List of pubkeys of revoked hardware
    revocation_list: Vec<PublicKey>,
    /// List of incoming (note, (old_tachygram, old_well_formation_proof),
    /// (new_tachygram, new_well_formation proof)) that have not been
    /// submitted to the ledger
    pub unfinalised_notes: Vec<(
        Note,
        (Tachygram, WellFormationProof),
        (Tachygram, WellFormationProof),
    )>,
    /// The latest ledger accumulator seen by the firmware.
    pub accumulator: Accumulator,
}

impl Firmware {
    pub fn new(
        account_state_cm: AccountStateCommitment,
        max_preconf_depth: u64,
        ledger: &Ledger,
    ) -> Self {
        Firmware {
            nonce: Nonce::default(),
            account_state_cm,
            max_preconf_depth,
            unfinalised_notes: Vec::new(),
            revocation_list: ledger.revocation_list(),
            accumulator: ledger.accumulator(),
        }
    }
}

impl Hardware {
    /// A new hardware wallet with nonce 0, initialised at the given
    /// account state commitment.
    pub fn new(
        account_state_cm: AccountStateCommitment,
        max_preconf_depth: u64,
        ledger: &Ledger,
    ) -> Self {
        let mut rng: StdRng = rand::make_rng();

        let firmware = Firmware::new(account_state_cm, max_preconf_depth, ledger);

        let private_key = PrivateKey(rng.random());
        let public_key = private_key.derive_pubkey();

        Self {
            attestation: Attestation(rng.random()),
            private_key,
            public_key,
            firmware,
        }
    }

    pub fn nonce(&self) -> Nonce {
        self.firmware.nonce
    }

    pub fn hardware_claim_proof(
        &self,
        signature: Signature,
        state_transition_proof: &StateTransitionProof,
    ) -> HardwareProof {
        let non_revocation_proof = NonRevocationProof(self.public_key, self.firmware.accumulator);
        assert!(state_transition_proof.verify());

        HardwareProof {
            attestation: self.attestation,
            pubkey: self.public_key,
            signature,
            nonce: self.firmware.nonce,
            non_revocation_proof,
        }
    }

    /// Sign over the nonce and the account state commitment
    pub fn sign_nonce_and_state_cm(&self) -> Signature {
        let nonce: u128 = self.firmware.nonce.inner().into();

        Signature(nonce ^ self.firmware.account_state_cm.0)
    }
}

impl State for Hardware {
    type Genesis = Self;
    type GenesisClaim = StateTransitionProof;

    type Claim = Tachygram;
    type ValidityProof = StateTransitionProof;

    fn genesis(
        genesis_state: &Self::Genesis,
        // State transition proof for account genesis
        genesis_claim: &StateTransitionProof,
        initial_state: &Self,
    ) -> Self::ValidityProof {
        // Sign initial account state cm
        let signature = initial_state.sign_nonce_and_state_cm();

        // ZK proof of signature
        let hardware_proof = genesis_state.hardware_claim_proof(signature, genesis_claim);

        // Return ZK proof of signature
        StateTransitionProof::Hardware(hardware_proof)
    }

    fn update(
        &mut self,
        claim: &Tachygram,
        _claim_validity_proof: &<Self::Claim as crate::claim::Claim>::ValidityProof,
        state_validity_proof: &StateTransitionProof,
    ) -> StateTransitionProof {
        // Increment nonce
        self.firmware.nonce.increment();

        // Update account state commitment
        self.firmware.account_state_cm = claim.msg;

        let signature = self.sign_nonce_and_state_cm();
        let hardware_proof = self.hardware_claim_proof(signature, state_validity_proof);

        StateTransitionProof::Hardware(hardware_proof)
    }

    fn prove_claim_inclusion(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::InclusionProof {
        unimplemented!()
    }

    fn prove_claim_uniqueness(
        &self,
        claim: &<Self::Claim as crate::claim::Claim>::SerialNumber,
        aux: &<Self::Claim as crate::claim::Claim>::UniquenessProofAux,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        unimplemented!()
    }
}

pub struct PrivateKey(pub u128);

#[derive(Debug, Clone, Copy)]
pub struct PublicKey(pub u128);

#[derive(Debug, Clone, Copy)]
pub struct Signature(pub u128);

impl Signature {
    pub fn verify(&self, pubkey: PublicKey, nonce: Nonce) -> bool {
        true
    }
}

impl PrivateKey {
    pub fn derive_pubkey(&self) -> PublicKey {
        PublicKey(self.0)
    }
}
