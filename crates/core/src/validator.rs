//! Root attestation: the permissioned iteration's stand-in for consensus.
//!
//! A [`ValidatorKey`] signs [`StateRoot`]s and a client pins its public key.
//! Nothing else in the system carries a validator signature: proofs served by
//! a vRPC or an archive are hash-only and name the root they verify under,
//! and a client asks a validator to attest that exact root
//! ([`ValidatorKey::attest`]) before relying on it. What the rest of the
//! system sees of that check is an [`AttestedRoot`]. Everything that exists
//! only because roots are signed lives here, so the permissionless direction
//! replaces this module with a chain-state proof and leaves the proof
//! services' messages unchanged.

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{Sigil, Signature, receipt_message};
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::Consensus;
use crate::resource::id::PublicKey;

/// The BIP340 message a validator signs to attest `root`.
fn signing_message(root: &StateRoot) -> Message {
    Message::from_digest(root.digest())
}

/// A validator's key for attesting [`StateRoot`]s (the permissioned iteration:
/// the validator signs each root it publishes; the permissionless direction
/// replaces the signature with a chain-state proof).
#[derive(Clone)]
pub struct ValidatorKey(Keypair);

impl ValidatorKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The validator's x-only public key — the identity a client pins a
    /// [`SignedRoot`] against.
    pub fn public(&self) -> XOnlyPublicKey {
        XOnlyPublicKey::from_keypair(&self.0).0
    }

    /// Sign `root` only if `ledger` has had it: the current root or an
    /// earlier one in its history. `None` for any other root, so a signature
    /// states that the validator's own ledger passed through `root`, not
    /// that `root` is its tip.
    pub fn attest<S: SigilStore>(
        &self,
        ledger: &Ledger<S>,
        root: &StateRoot,
    ) -> Option<SignedRoot> {
        ledger
            .history_leaf_count_of(&root.digest())
            .map(|_| self.sign(*root))
    }

    /// Sign the receipt that preconfirms `sigil` under validator sequencing:
    /// the promise that consensus will accept it. The caller signs only a
    /// sigil it has admitted, one it checked would be accepted in the next
    /// block. Verified with [`verify_receipt`](crate::claim::sigil::verify_receipt)
    /// against this key.
    ///
    /// The same key signs roots, so a receipt must never pass for a signed
    /// root. A root signature is over the root digest itself, which is the
    /// all-zero digest, a `hash_pair` peak bag, or the `hash_bytes` of a
    /// 32-byte history leaf; a receipt is over the `hash_bytes` of a 193-byte
    /// preimage ([`receipt_message`]). `hash_bytes` absorbs a tag distinct
    /// from `hash_pair`'s and the input length, so the two can only coincide
    /// through a hash collision.
    pub fn receipt(&self, sigil: &Sigil) -> Signature {
        let validator = PublicKey(self.public());
        Signature(SECP256K1.sign_schnorr_no_aux_rand(&receipt_message(&validator, sigil), &self.0))
    }

    /// Sign `root`, producing a [`SignedRoot`] a client can trust out-of-band.
    /// Not public: outside this crate a root is signed only through
    /// [`Self::attest`], against a ledger that has had it.
    pub(crate) fn sign(&self, root: StateRoot) -> SignedRoot {
        SignedRoot {
            root,
            validator: self.public(),
            signature: SECP256K1.sign_schnorr_no_aux_rand(&signing_message(&root), &self.0),
        }
    }
}

/// A [`StateRoot`] with the validator's BIP340 Schnorr signature over it, so a
/// client can trust a root fetched from an untrusted RPC by checking the
/// signature against the validator's known public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root: StateRoot,
    pub validator: XOnlyPublicKey,
    pub signature: schnorr::Signature,
}

impl SignedRoot {
    /// Whether `signature` is a valid attestation of `root` by `validator`.
    /// The caller must *additionally* check `validator` is the validator it
    /// expects — a valid signature by an unknown key proves nothing.
    pub fn verify(&self) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.signature,
                &signing_message(&self.root),
                &self.validator,
            )
            .is_ok()
    }

    /// The attested [`StateRoot`], but only if this root is signed by *exactly*
    /// `expected_validator` and the signature verifies (a valid signature by
    /// any other key proves nothing). `None` otherwise.
    pub fn checked_root(&self, expected_validator: &XOnlyPublicKey) -> Option<StateRoot> {
        (self.validator == *expected_validator && self.verify()).then_some(self.root)
    }

    /// This root as one `expected_validator` attested, or `None` unless
    /// [`Self::checked_root`] passes.
    pub fn attested(&self, expected_validator: &XOnlyPublicKey) -> Option<AttestedRoot> {
        self.checked_root(expected_validator).map(AttestedRoot)
    }
}

/// A validator's answer to a request for a root's signature: the
/// [`SignedRoot`], with the consensus and DA marker its ledger runs. A
/// signature is worth something only to a party on the validator's
/// consensus, so a client compares `consensus` with its own before using it;
/// a node relaying it compares `marker` too, which wallets ignore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootAttestation {
    pub signed: SignedRoot,
    pub consensus: Consensus,
    pub marker: String,
}

/// A proof service's response, with the consensus the serving node's ledger
/// runs and the validator's signature over the root it verifies under when
/// the service has it: a vRPC or archive serves hash-only proofs, but may
/// relay the signature so a client is spared the round trip to the
/// validator. A proof from a node on another consensus is over another
/// network's history, so a client compares `consensus` with its own before
/// anything else. The relay is a convenience, not evidence: a client checks
/// the signature against the key it pins exactly as one it fetched itself,
/// and fetches itself when none comes. This lives here, not with the proof
/// types, so removing signatures removes the attested response and leaves
/// the proofs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestedResponse<T> {
    pub response: T,
    pub consensus: Consensus,
    pub attestation: Option<SignedRoot>,
}

/// A [`StateRoot`] with a verified signature by the key its maker checked it
/// against: what a client holds before relying on a proof that verifies
/// under that root. Only [`SignedRoot::attested`] makes one, so code that
/// takes it never handles a signature or a key.
///
/// The type cannot know which key a client pins. That the key checked is the
/// pinned one is the maker's responsibility; the wallet's only maker is
/// `glass_wallet::validator::ValidatorClient`, which is built with that key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttestedRoot(StateRoot);

impl AttestedRoot {
    pub fn root(&self) -> StateRoot {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{LedgerConfig, Pruned};
    use crate::testing::{bundle, sigil, validator_key};

    /// A validator attests any root its ledger has had, the tip or an
    /// earlier one, and no other; the attestation is of that root alone and
    /// by that key alone.
    /// A validator signs roots and receipts with one key: a receipt does not
    /// verify as a signature over the root its sigil is anchored at, nor
    /// that root's signature as a receipt, and only this key's receipt
    /// verifies.
    #[test]
    fn a_receipt_is_not_a_signed_root_nor_the_reverse() {
        use crate::claim::sigil::verify_receipt;
        let key = validator_key(1);
        let validator = PublicKey(key.public());
        let receipt = key.receipt(&sigil(1));
        assert!(verify_receipt(&validator, &sigil(1), &receipt));
        assert!(!verify_receipt(&validator, &sigil(2), &receipt));
        assert!(!verify_receipt(
            &PublicKey(validator_key(2).public()),
            &sigil(1),
            &receipt
        ));
        let root = StateRoot(sigil(1).anchor);
        let signed = key.sign(root);
        assert!(signed.verify());
        let posing = SignedRoot {
            root,
            validator: key.public(),
            signature: receipt.0,
        };
        assert!(!posing.verify());
        assert!(!verify_receipt(
            &validator,
            &sigil(1),
            &Signature(signed.signature)
        ));
    }

    #[test]
    fn attests_only_roots_the_ledger_has_had() {
        let key = validator_key(5);
        let mut ledger = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let earlier = ledger.root();
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = ledger.root();

        for root in [StateRoot::genesis(), earlier, tip] {
            let signed = key.attest(&ledger, &root).expect("a root in the history");
            assert_eq!(signed.attested(&key.public()).map(|a| a.root()), Some(root));
        }
        assert!(key.attest(&ledger, &StateRoot([0xab; 32])).is_none());

        let signed = key.attest(&ledger, &earlier).unwrap();
        assert!(signed.attested(&validator_key(6).public()).is_none());
        let forged = SignedRoot {
            root: tip,
            ..signed
        };
        assert!(forged.attested(&key.public()).is_none());
    }
}
